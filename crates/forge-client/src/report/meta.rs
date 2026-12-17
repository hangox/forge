//! `forge report` 的结构化诊断上下文——命令行、身份、传输/网络上下文、同步阶段结果、
//! 各阶段耗时。跟 [`crate::clientlog`] 的完整日志正文是互补关系，不是重复：日志正文里的
//! `tracing` 结构化字段（`kind=...`/`bytes=...`）人读/grep 都行，但要求"这次运行到底有没有
//! 拿到 clientEndpointId""git HEAD 是不是 dirty"这类**恒定存在、不依赖某一行日志有没有被
//! 打印过**的结构化事实，就得单独存一份——这正是本模块的职责。
//!
//! **持久化到磁盘、不是只留在内存**：`forge report <jobId>` 是另一次进程调用，看不到
//! `forge run` 那次进程的内存状态。这里用全局可变累积器（[`update`]）在一次命令执行期间
//! 逐步填充，每完成一个里程碑就 [`flush`] 一次——这样即使进程中途被杀（今天真实发生过的
//! "查不出原因"场景），已经写盘的这部分诊断信息不会跟着丢。
//!
//! **落盘格式是 JSON Lines，不是单个 JSON 对象——2026-08-27 QA 提前设计评审后改的**：
//! 一个 job 经常被好几个独立进程先后碰过（先 `forge run`，隔很久再单独 `forge pull
//! <jobId>` 去排查差量问题），每个进程只该往同一份 `<jobId>.meta.jsonl` **追加**自己的记录，
//! 不能覆盖前一个进程已经写好的内容——旧设计是单个 JSON 对象整体覆盖，后一个进程的
//! `flush()` 会把前一个进程记录的 runner/transport/sync 信息全部冲掉。[`load_all_invocations`]
//! 负责把这些记录按 [`ReportMeta::invocation_id`] 去重（同一进程多次 `flush()` 只留最后
//! 一次快照）后按时间排序，还原成"这个 job 先后被谁碰过"的一条时间线。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncStageMeta {
    pub mode: Option<String>,
    pub files: Option<u64>,
    pub bytes: Option<u64>,
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StageTimings {
    /// 排队等 runner（`status=waiting` 到分配成功/超时/取消）——`None` 表示这次构建一提交
    /// 就是 `leased`，压根没有排队阶段，不是"没测到"。
    pub queue_wait_ms: Option<u64>,
    /// 同步（`sync_inline` 整段：workspace-init/manifest/git 判定/changeset|full 传输）。
    pub sync_ms: Option<u64>,
    /// 构建（ready 之后：等 running、流日志、等终态）。
    pub build_ms: Option<u64>,
    /// 拉产物（自动 pull 那一步，`--no-pull` 时为 `None`）。
    pub pull_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReportMeta {
    /// 这条记录是哪个进程写的——= 该进程的 `clientlog` session id（`sess_<毫秒>_<pid>`）。
    /// 同一个 job 可能有多条记录（先 `forge run`，后 `forge pull`），靠这个字段区分/去重，
    /// **不是**给用户看的展示字段。
    pub invocation_id: String,
    pub subcommand: String,
    pub command_line: Vec<String>,
    pub forge_version: String,
    pub os: String,
    pub arch: String,
    pub hostname: Option<String>,
    pub client_endpoint_id: Option<String>,
    pub workdir: Option<String>,
    pub workspace_tag: Option<String>,
    pub project: Option<String>,
    pub git_head: Option<String>,
    pub git_dirty: Option<bool>,
    pub manager_url: Option<String>,
    /// 提交时"声明"的 transport（跟 `cli/run.rs::declared_transport` 同一个值，同样的
    /// "仅供参考、不可当真"限定——真正走哪条路看 `workspace_transport_kind`/`job_transport_kind`）。
    pub declared_transport: Option<String>,
    pub network_mode: Option<String>,
    pub force_relay: Option<bool>,
    pub job_id: Option<String>,
    pub runner_id: Option<String>,
    pub runner_name: Option<String>,
    pub runner_http_url: Option<String>,
    /// 预同步实际选定的 transport 种类（`iroh`/`http`）。relay 还是 direct、Iroh session id
    /// 这类更细的选路信息不重复搬到这里——`network/session.rs` 已经用 `tracing::warn!` 记了
    /// （`session_id`/`path_kind` 字段），`clientlog` 落盘后就在 `client.log` 里，这里只留一个
    /// 索引级别的字段，避免两处各记一份、迟早分叉。
    pub workspace_transport_kind: Option<String>,
    pub job_transport_kind: Option<String>,
    pub sync: Option<SyncStageMeta>,
    pub stage_timings: StageTimings,
    /// 是否命中 `FORGE_PLUGIN_PATH` 本地覆盖（docs/design/48 §4.3，杜绝排障误判）。
    #[serde(default, rename = "pluginOverride", skip_serializing_if = "Option::is_none")]
    pub plugin_override: Option<bool>,
    /// 命中 `FORGE_PLUGIN_PATH` 本地覆盖时的插件路径映射（`<plugin_name> -> <path>`）。
    #[serde(default, rename = "pluginOverridePaths", skip_serializing_if = "BTreeMap::is_empty")]
    pub plugin_override_paths: BTreeMap<String, String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub exit_code: Option<i32>,
}

static META: OnceLock<Mutex<ReportMeta>> = OnceLock::new();

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 在 `main()` 里、`clientlog::init()` 之后调用一次。**多次调用只有第一次生效**
/// （`get_or_init`）——`main.rs` 是唯一调用点，不需要处理"重复初始化该保留哪份"这种场景。
pub fn init(subcommand: &str, command_line: Vec<String>) {
    META.get_or_init(|| {
        Mutex::new(ReportMeta {
            // 必须在 clientlog::init() 之后调用——这里读的就是那一步生成的 session id。
            // 读不到（理论上不该发生）就留空字符串，不 panic：可观测性设施不该因为自己的
            // 初始化时序问题反过来阻断命令本身。
            invocation_id: crate::clientlog::current_invocation_id().unwrap_or_default(),
            subcommand: subcommand.to_string(),
            command_line,
            forge_version: env!("FORGE_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            started_at_ms: unix_millis(),
            ..Default::default()
        })
    });
}

/// 累积式更新——调用方（`main.rs`/`cli/run.rs`）在拿到新信息的当下就填一笔，不用把所有
/// 字段一次性传进一个构造函数。`init()` 还没调用过时静默跳过：这是可观测性设施，不该因为
/// 初始化时序问题让调用方多一层要处理的错误。
pub fn update(f: impl FnOnce(&mut ReportMeta)) {
    if let Some(m) = META.get() {
        f(&mut m.lock().unwrap());
    }
}

pub fn snapshot() -> Option<ReportMeta> {
    META.get().map(|m| m.lock().unwrap().clone())
}

pub fn set_exit_code(code: i32) {
    update(|m| {
        m.exit_code = Some(code);
        m.finished_at_ms = Some(unix_millis());
    });
}

/// `<日志路径>.meta.jsonl`——跟日志同目录、同 stem，`forge report` 按同一条规则找回去；
/// `clientlog::promote_to_job` 把日志文件改名时，也把这个文件一起改名，两者始终成对。
pub fn meta_path_for_log(log_path: &Path) -> PathBuf {
    log_path.with_extension("meta.jsonl")
}

/// 每完成一个里程碑调用一次——**追加**当前快照为一行，不是覆盖整个文件（同一个 job 可能被
/// 好几个独立进程先后写，覆盖会冲掉前一个进程的记录，见本文件头的说明）。找不到当前会话
/// 日志路径（`clientlog` 未初始化）时静默跳过。不用 `?` 往上传播：落盘失败不该打断正在
/// 进行的构建。
pub fn flush() {
    if let Some(path) = crate::clientlog::current_path()
        && let Err(err) = append_line(&meta_path_for_log(&path))
    {
        tracing::warn!(error = %err, "落盘诊断上下文失败（不影响命令本身）");
    }
}

fn append_line(path: &Path) -> Result<()> {
    let Some(meta) = snapshot() else { return Ok(()) };
    let line = serde_json::to_string(&meta).context("序列化 report meta 失败")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("打开 {} 失败", path.display()))?;
    writeln!(file, "{line}").with_context(|| format!("写入 {} 失败", path.display()))?;
    Ok(())
}

/// 读一个 job 的完整诊断历史——可能有好几个独立进程先后往同一个 jsonl 里追加过记录（今天
/// 真实工作流：先 `forge run`，隔很久再单独 `forge pull <jobId>` 排查差量问题）。按
/// [`ReportMeta::invocation_id`] 去重，同一进程的多条记录只留**最后一次** `flush()` 的快照
/// （更完整），再按 `started_at_ms` 排序还原成时间线。
///
/// 单行解析失败（残缺的部分写入、以后格式变了）跳过、不影响其它行；文件本身读不到（还没有
/// 任何进程为这个 job 落过盘）返回空列表，不是错误。
pub fn load_all_invocations(path: &Path) -> Vec<ReportMeta> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut by_invocation: HashMap<String, ReportMeta> = HashMap::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(meta) = serde_json::from_str::<ReportMeta>(line) {
            by_invocation.insert(meta.invocation_id.clone(), meta);
        }
    }
    let mut result: Vec<ReportMeta> = by_invocation.into_values().collect();
    result.sort_by_key(|m| m.started_at_ms);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_path_for_log_appends_meta_jsonl_next_to_the_log_stem() {
        let log = Path::new("/x/y/job_abc123.log");
        assert_eq!(meta_path_for_log(log), Path::new("/x/y/job_abc123.meta.jsonl"));
    }

    fn sample(invocation_id: &str, subcommand: &str, started_at_ms: u64) -> ReportMeta {
        ReportMeta {
            invocation_id: invocation_id.to_string(),
            subcommand: subcommand.to_string(),
            command_line: vec!["forge".to_string(), subcommand.to_string()],
            forge_version: "v0.7.6".to_string(),
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            started_at_ms,
            ..Default::default()
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-meta-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 【任务本体】QA 挖出的场景：`forge run`（invocation A）和后续独立的 `forge pull`
    /// （invocation B）各自往同一个 jsonl 追加了记录——`load_all_invocations` 必须把两条都
    /// 收进结果，不是"后一个覆盖前一个"。
    #[test]
    fn load_all_invocations_keeps_records_from_multiple_separate_processes() {
        let dir = temp_dir("multi-invocation");
        let path = dir.join("job_x1.meta.jsonl");
        let line_a = serde_json::to_string(&sample("sess_1_100", "run", 1_000)).unwrap();
        let line_b = serde_json::to_string(&sample("sess_2_200", "pull", 5_000)).unwrap();
        std::fs::write(&path, format!("{line_a}\n{line_b}\n")).unwrap();

        let all = load_all_invocations(&path);
        assert_eq!(all.len(), 2, "两个独立进程各自的记录都应该保留，不能互相覆盖");
        assert_eq!(all[0].subcommand, "run", "应该按 started_at_ms 排序，run 更早");
        assert_eq!(all[1].subcommand, "pull");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一个进程多次 `flush()`（构建过程中的多个里程碑）会写多行、但 `invocation_id` 相同——
    /// 去重只留最后一行（信息最完整的那次快照），不是把同一个进程的中间态也当成独立记录。
    #[test]
    fn load_all_invocations_dedupes_same_invocation_keeping_the_last_snapshot() {
        let dir = temp_dir("dedupe-same-invocation");
        let path = dir.join("job_x2.meta.jsonl");
        let mut partial = sample("sess_1_100", "run", 1_000);
        partial.exit_code = None; // 中途快照：还没结束
        let mut complete = partial.clone();
        complete.exit_code = Some(0); // 最终快照：已经结束
        let line1 = serde_json::to_string(&partial).unwrap();
        let line2 = serde_json::to_string(&complete).unwrap();
        std::fs::write(&path, format!("{line1}\n{line2}\n")).unwrap();

        let all = load_all_invocations(&path);
        assert_eq!(all.len(), 1, "同一个 invocation_id 只应该保留一条记录");
        assert_eq!(all[0].exit_code, Some(0), "应该保留最后一次（信息最完整的）快照");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_all_invocations_skips_unparseable_lines_without_failing_the_whole_file() {
        let dir = temp_dir("skip-bad-line");
        let path = dir.join("job_x3.meta.jsonl");
        let good = serde_json::to_string(&sample("sess_1_100", "run", 1_000)).unwrap();
        std::fs::write(&path, format!("这不是合法 JSON\n{good}\n\n")).unwrap();

        let all = load_all_invocations(&path);
        assert_eq!(all.len(), 1, "坏行应该被跳过，不应该让整份历史读取失败");
        assert_eq!(all[0].subcommand, "run");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_all_invocations_returns_empty_when_file_does_not_exist() {
        let dir = temp_dir("missing-file");
        let result = load_all_invocations(&dir.join("does-not-exist.meta.jsonl"));
        assert!(result.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
