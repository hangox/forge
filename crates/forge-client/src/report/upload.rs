//! 诊断报告上传的**共享编排层**（2026-09-15）。
//!
//! 两个调用方，同一份实现：
//! - **CLI**：`forge report [jobId]`（`cli/report.rs`）——人敲的命令行；
//! - **本机观察台**：抽屉里「上报诊断报告」卡片（`ui/mod.rs` 的 `/api/report`）——浏览器点一下。
//!
//! ## 为什么必须是一份
//! 这条链路上有若干**只有踩过才知道**的决定，两处各写一遍必然漂移，而漂移不会报错：
//! 「挑哪份日志」（要排除自己这次调用新建的 session 日志，否则"用户想补传上一次失败"这个
//! 最典型的场景会把自己的空日志传上去）、「manager 不认识这个 jobId 时退化重传」、
//! 「413/507/503 是三种不同的确定性拒绝」。任何一条在两处长得不一样，都会让排查者拿到的
//! 报告与他以为的不是同一份。
//!
//! ## 两段式（`pack` / `send`）不是拆着好看
//! - `pack` 是**纯本地**的（读盘 + 打 tar.gz），对外只承诺"包长什么样"；
//! - `send` 才碰网络。
//!
//! 分界处正是调用方各自需要不同东西的地方：CLI 要在发送**之前**把"日志被截断了 / 这是一次
//! 进行中构建的快照 / 我马上要上传 X MB"打给用户（打晚了就成了"上传完之后再说我正在上传"），
//! 而浏览器那边要在同一个分界点把进度从"打包中"切成"上传中"。硬合成一个函数，两边都得
//! 拿到一个"半个包 + 一堆标志"，反而更绕。
//!
//! ## 不做脱敏
//! 与 `cli/report.rs` 同一条：project token、代理密码、本地路径都会原样进包。用户明确要求的
//! 取舍（内部系统，脱敏反而妨碍定位）。**这一层不做任何过滤**，界面上要把这句话原样说给
//! 上传的人听（`ui-app` 的「这次会打包」那段）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::api::ManagerClient;
use crate::api::Rejected;
use crate::api::manager::{UploadProgress, UploadReportResponse};
use crate::report::bundle::{self, BaselineFile, ReportInputs};

/// 一次上传的输入。字段与 `forge report` 的五个来源一一对应，**没有可选的口径开关**——
/// 两个调用方的差别只有"给不给 jobId / 能不能拿到 project_root"，不是两种行为。
pub struct UploadRequest<'a> {
    /// 挂在哪条构建上。`None` = 不挂 jobId 的报告（整机范围 / register 失败这类）。
    pub job_id: Option<&'a str>,
    /// 要上传的客户端日志（`pack` 阶段读它的字节）。
    pub log_path: &'a Path,
    /// 工程根（`.forge/config.toml`、`.forge/outputs/` 的所在地）。拿不到时包里少这两块，
    /// 但**不影响上传能不能成功**——`forge report` 在工程外也能跑。
    pub project_root: Option<&'a Path>,
    pub token: &'a str,
    pub hostname: Option<&'a str>,
    pub endpoint_id: Option<&'a str>,
    /// 随包带上的连通性自诊断结论文本（`network::diagnostics::render_diagnosis(..).message`）。
    /// **由调用方跑好并渲染后传进来**——这一层不发任何探测请求（它的单测因此不需要网络）。
    pub network_diagnosis: &'a str,
}

/// 已经打好、还没发出去的包。
#[derive(Debug)]
pub struct PreparedReport {
    pub gzip_bytes: Vec<u8>,
    /// 日志超过单包上限、前面的内容被丢掉了（包里 client.log 开头有明确标注）。
    pub truncated: bool,
    /// 这是一次**仍在进行中**的构建的快照（还没观测到 `forge run` 结束）。
    pub in_progress: bool,
}

impl PreparedReport {
    pub fn size_bytes(&self) -> u64 {
        self.gzip_bytes.len() as u64
    }
}

/// 上传成功。
#[derive(Debug)]
pub struct UploadSuccess {
    pub report_id: String,
    /// **服务端真正落库的那个 jobId**（可能是 `None`）——不是调用方请求时想挂的那个。
    /// manager 不认识原 jobId 时会退化重传，那时两者不同（见 [`send`]）。
    pub job_id: Option<String>,
    /// 这次发出去的 gzip 包大小。
    pub gzip_bytes: u64,
    pub truncated: bool,
    pub in_progress: bool,
    /// 发生了"manager 不认识 `<jobId>`、改成不挂 jobId 重传"这件事。
    pub retried_without_job: bool,
}

/// 失败的分型。**五种**，每一种的下一步动作都不同——把它们压成一个 `String` 是这条链路上
/// 最省事也最没用的做法（界面上要靠它给不同的文案与不同的按钮）。
#[derive(Debug)]
pub enum UploadFailure {
    /// 传输层失败（连不上、中途被 reset、超时）。**重试是同一份内容，不会重复上传**。
    Transport(String),
    /// 413：单份报告超过服务端上限（本地已经截断过仍然超限）。
    TooLarge(Rejected),
    /// 507：服务端报告存储满了。**不是上传方的问题**，重试要等维护者清理。
    StorageFull(Rejected),
    /// 503：manager 没配报告存储目录（功能关闭）。
    StorageUnconfigured(Rejected),
    /// 其余确定性拒绝（4xx 等）。
    Rejected(Rejected),
}

impl UploadFailure {
    /// 稳定短码——**给界面分型用**，不是给日志看的（日志里有完整的 `Rejected` 描述）。
    ///
    /// 取值与设计稿 §11.2 的失败码表逐字对应（`network`/`413`/`507`/`503`），前端按它选文案；
    /// 多出来的 `rejected` 是"服务端拒了、但不属于上面四类"的兜底，**不能被合并进任何一类**：
    /// 合并会让一个没见过的拒绝显示成"存储满了"这类具体原因，用户照着做还是失败。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Transport(_) => "network",
            Self::TooLarge(_) => "413",
            Self::StorageFull(_) => "507",
            Self::StorageUnconfigured(_) => "503",
            Self::Rejected(_) => "rejected",
        }
    }

    /// 给人看的原始描述（含服务端原话）——界面与 CLI 都原样带出去，不各自再拼一遍。
    pub fn detail(&self) -> String {
        match self {
            Self::Transport(err) => err.clone(),
            Self::TooLarge(r) | Self::StorageFull(r) | Self::StorageUnconfigured(r) | Self::Rejected(r) => {
                r.to_string()
            }
        }
    }

    /// 取回服务端那次拒绝（`Transport` 没有可取的——它是传输层失败，压根没拿到响应）。
    ///
    /// **存在的理由只有一个**：退出码 / 错误码那一套判据（`cli::exit_codes::exit_code_for_rejected`）
    /// 吃的是 `Rejected`（它按 `retryable` 分流，而那是协议字段、不是这里能重算的东西）。
    /// 调用方**必须**处理 `None`——那是"没有对端答复"这一类的信号，**不能**用一个默认的
    /// `Rejected` 补上（补出来会得到一个"服务端拒绝了"的结论，而实际是根本没送到）。
    pub fn into_rejected(self) -> Option<Rejected> {
        match self {
            Self::Transport(_) => None,
            Self::TooLarge(r) | Self::StorageFull(r) | Self::StorageUnconfigured(r) | Self::Rejected(r) => Some(r),
        }
    }
}

/// 阶段一：把本机材料打成 gzip 包。**不发任何网络请求**（调用方可以放心丢进 `spawn_blocking`）。
pub fn pack(req: &UploadRequest<'_>) -> Result<PreparedReport> {
    let log_bytes = std::fs::read(req.log_path)
        .with_context(|| format!("读取 {} 失败", req.log_path.display()))?;
    let meta_path = crate::report::meta::meta_path_for_log(req.log_path);
    // 一个 job 可能被好几个独立进程先后碰过（`forge run` + 后续单独的 `forge pull <jobId>`）
    // ——收进这个 jobId 下的**全部**记录，不是"最近一次进程覆盖前面的"。
    let invocations = crate::report::meta::load_all_invocations(&meta_path);
    let in_progress = bundle::is_in_progress(&invocations);

    let (config_toml, range_probe_cache, baseline_files) = match req.project_root {
        Some(root) => (
            std::fs::read(root.join(".forge").join("config.toml")).ok(),
            std::fs::read(root.join(".forge").join("range-probe-cache.json")).ok(),
            collect_baseline_files(root),
        ),
        None => (None, None, Vec::new()),
    };

    let inputs = ReportInputs {
        log_bytes,
        invocations,
        network_diagnosis: req.network_diagnosis.to_string(),
        config_toml,
        range_probe_cache,
        baseline_files,
    };
    let (gzip_bytes, truncated) = bundle::build_gzip(inputs)?;
    Ok(PreparedReport { gzip_bytes, truncated, in_progress })
}

/// 阶段二：把包发给 manager。
///
/// 返回 `Ok(Err(..))` 是**对端给了确定答复**（含 5xx 里那几个明确定义的拒绝），`Err(..)` 才是
/// "本地这一步就没做成"（读盘失败、打不了包）。与 `api::parse_response` 的两层 `Result`
/// 同一条约定，不发明第二种。
///
/// ## `JOB_NOT_FOUND` 为什么要退化重传
/// 2026-08-28 e2e-report 真机实测：本地照样会为一个"从来没真正提交成功过"的 jobId 落一份
/// `<jobId>.log`，而 manager 的 `requireOwnJob` 会在写盘之前就 404 —— **这次上传的字节完全
/// 白传**。而"命令失败了想补传诊断"恰恰是最典型的用法，这一刻本地这份日志仍然是有价值的
/// 诊断材料，不该因为 jobId 无效就整个丢弃。
pub async fn send(
    req: &UploadRequest<'_>,
    prepared: PreparedReport,
    mgr: &ManagerClient,
    progress: Option<std::sync::Arc<UploadProgress>>,
) -> Result<Result<UploadSuccess, UploadFailure>> {
    let gzip_bytes = prepared.gzip_bytes;
    let gzip_len = gzip_bytes.len() as u64;
    // 只在 `job_id.is_some()` 时才需要留一份重试用的字节（多数情况下没有这个分支，不为这个
    // 边界场景让每次上传都白付一次大文件的 clone 代价）。
    let retry_body = req.job_id.map(|_| gzip_bytes.clone());

    let resp = match mgr
        .upload_report_with_progress(
            req.token,
            req.job_id,
            req.hostname,
            req.endpoint_id,
            gzip_bytes,
            progress.clone(),
        )
        .await
    {
        Ok(inner) => inner,
        Err(err) => return Ok(Err(UploadFailure::Transport(format!("{err:#}")))),
    };

    let (resp, retried) = match (resp, retry_body) {
        (Err(rejected), Some(body)) if rejected.code.as_deref() == Some("JOB_NOT_FOUND") => {
            match mgr
                .upload_report_with_progress(req.token, None, req.hostname, req.endpoint_id, body, progress)
                .await
            {
                Ok(inner) => (inner, true),
                Err(err) => return Ok(Err(UploadFailure::Transport(format!("{err:#}")))),
            }
        }
        (resp, _) => (resp, false),
    };

    match resp {
        Ok(UploadReportResponse { report_id, job_id, .. }) => Ok(Ok(UploadSuccess {
            report_id,
            job_id,
            gzip_bytes: gzip_len,
            truncated: prepared.truncated,
            in_progress: prepared.in_progress,
            retried_without_job: retried,
        })),
        Err(rejected) => Ok(Err(classify(rejected))),
    }
}

/// 把一次拒绝分到五种里。**507/503 单列**：它们在 HTTP 数字上是 5xx，但接口契约里是明确定义的
/// 确定性拒绝（一个要人清理、一个是功能没开），既不是"服务器一时故障"也不是"上传方做错了什么"
/// ——说成后者会让用户开始乱试（`api::classify_error_response_with` 里同一条判据）。
fn classify(rejected: Rejected) -> UploadFailure {
    match rejected.http_status {
        Some(413) => UploadFailure::TooLarge(rejected),
        Some(507) => UploadFailure::StorageFull(rejected),
        Some(503) => UploadFailure::StorageUnconfigured(rejected),
        _ => UploadFailure::Rejected(rejected),
    }
}

/// 要上传哪份客户端日志。
///
/// 有 `job_id` 就精确定位 `<jobId>.log`；没有就在日志目录里挑 mtime 最新的一份 `.log` 文件
/// ——无论它是已经改名过的 `<jobId>.log` 还是仍留着临时名字的 `sess_*.log`（`register` 失败等
/// 从未拿到 jobId 的场景），"最近一次命令的日志"都是同一个意图的正确近似。
pub fn resolve_log_path(job_id: Option<&str>) -> Result<Option<PathBuf>> {
    // 🔴 2026-08-28 e2e-report 真机实测的真事故：`forge report` 自己这次调用一启动就会建一份
    // 新的 session 日志（`clientlog::init()`，main.rs 最开头无条件调用），mtime 必然比"真正
    // 出问题的那次调用"更新——"挑 mtime 最新"的旧逻辑因此**系统性地捡到自己**，上传成功、
    // 下载下来却是空的，而且不报错。**这恰恰发生在"用户想补传上一次失败"这个最典型的场景**。
    //
    // ⚠️ 本机观察台那条路径上，"自己"是**常驻 daemon 的 session 日志**——它一直在写，所以
    // 它天然是目录里最新的那份；不排除它的话，整机范围永远只会传 daemon 自己的启动日志。
    // 同一个变量、同一个修法，两处都需要（这里再抽一次只是因为它原来写死在 CLI 的
    // `resolve_log_path` 里，而那两行现在被两边共享）。
    let exclude_self = crate::clientlog::current_path();
    resolve_log_path_in(&crate::clientlog::resolve_log_dir(), job_id, exclude_self.as_deref())
}

/// [`resolve_log_path`] 拆出目录参数的版本——`clientlog::resolve_log_dir()` 依赖真实
/// cwd/`$HOME`，测试没法方便重定向；拆出来之后测试直接喂一个临时目录，验的是这段扫描/排序
/// 逻辑本身，不是重新在测试里抄一遍同样的算法去跟自己比对。
///
/// `exclude`：当前进程自己的日志文件路径——`None`（job_id 已知，走精确定位那条分支）时用不上；
/// `job_id` 为 `None`（mtime 最新兜底）时必须排除，理由见 [`resolve_log_path`]。
pub fn resolve_log_path_in(dir: &Path, job_id: Option<&str>, exclude: Option<&Path>) -> Result<Option<PathBuf>> {
    match job_id {
        Some(id) => {
            let path = dir.join(format!("{id}.log"));
            Ok(if path.is_file() { Some(path) } else { None })
        }
        None => {
            let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("log") {
                        continue;
                    }
                    if Some(path.as_path()) == exclude {
                        continue;
                    }
                    if let Ok(metadata) = entry.metadata()
                        && let Ok(modified) = metadata.modified()
                    {
                        candidates.push((modified, path));
                    }
                }
            }
            candidates.sort_by_key(|(t, _)| *t);
            Ok(candidates.pop().map(|(_, p)| p))
        }
    }
}

/// **多目录**版本：一条记录的客户端日志可能落在两处之一——`<工程>/.forge/logs/`（在工程内
/// 跑的那次）或 `~/.forge/logs/`（在任何工程之外跑的，比如 register 失败）。选哪一处是
/// `clientlog::log_dir()` 在**那一刻的 cwd** 决定的，而事后从别处（本机观察台的常驻
/// daemon）回看时，那个 cwd 早就不在了 ⇒ **只能两处都找**。
///
/// 这是 [`resolve_log_path`] 为什么不够用的原因：它用的是 `resolve_log_dir()`，取的是
/// **当前进程 cwd** 推出来的那一个目录——对 CLI 成立（用户就在那个目录里敲命令），对
/// 常驻 daemon 不成立（它的 cwd 与用户那条构建无关）。
///
/// `Some(job_id)`：按 `dirs` 的顺序取第一个命中的（调用方把"更可能是它"的目录放前面）。
/// `None`：跨全部目录取 mtime 最新的那一份，`exclude` 仍然要排除（常驻 daemon 自己的
/// session 日志在 `~/.forge/logs/` 下一直写，它天然是最新的）。
pub fn resolve_log_path_in_any(dirs: &[PathBuf], job_id: Option<&str>, exclude: Option<&Path>) -> Option<PathBuf> {
    match job_id {
        Some(_) => dirs.iter().find_map(|dir| resolve_log_path_in(dir, job_id, None).ok().flatten()),
        None => dirs
            .iter()
            .filter_map(|dir| resolve_log_path_in(dir, None, exclude).ok().flatten())
            .filter_map(|path| {
                let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
                Some((modified, path))
            })
            .max_by_key(|(modified, _)| *modified)
            .map(|(_, path)| path),
    }
}

/// "本地基线文件的 sha256 与大小"——`.forge/outputs/` 是 `forge pull` 落产物的地方，也是
/// APK 差量拉取（`pull/apk_delta.rs`）用作本地基线的位置。这里只通用地枚举这个目录算
/// sha256/大小，不需要理解差量逻辑本身——今天排查三个差量 bug 时"基线到底是不是预期的那份包"
/// 是关键线索之一，靠人读代码才定位到，这里让它成为报告里现成的一个字段。
fn collect_baseline_files(project_root: &Path) -> Vec<BaselineFile> {
    let outputs_dir = project_root.join(".forge").join("outputs");
    let mut result = Vec::new();
    let Ok(entries) = std::fs::read_dir(&outputs_dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok((size, sha256)) = sha256_file(&path) else { continue };
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        result.push(BaselineFile { name, size, sha256 });
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}

/// 流式计算 sha256——基线文件可能是上百 MB 的 APK，不整份读进内存。
fn sha256_file(path: &Path) -> Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path).with_context(|| format!("打开 {} 失败", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).with_context(|| format!("读取 {} 失败", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let sha256 = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((total, sha256))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-upload-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_log_path_in_finds_exact_file_when_job_id_given() {
        let dir = temp_dir("resolve-exact");
        std::fs::write(dir.join("job_abc.log"), "hi").unwrap();

        let found = resolve_log_path_in(&dir, Some("job_abc"), None).unwrap();
        assert_eq!(found, Some(dir.join("job_abc.log")));

        let missing = resolve_log_path_in(&dir, Some("job_does_not_exist"), None).unwrap();
        assert_eq!(missing, None, "job_id 对应的日志不存在时应该返回 None，不是 panic 或猜一个");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `resolve_log_path_in(dir, None, ..)` 的核心行为——mtime 最新的 `.log` 文件胜出，不是按
    /// 文件名排序、也不是随便挑一个；非 `.log` 文件要被忽略。用真实文件系统 mtime（写入之间
    /// 加一点间隔保证顺序确定），不是伪造值。
    #[test]
    fn resolve_log_path_in_picks_most_recently_modified_log_file() {
        let dir = temp_dir("resolve-latest");
        std::fs::write(dir.join("sess_1.log"), "old").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("job_new.log"), "new").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("not-a-log.txt"), "ignore me").unwrap();

        let picked = resolve_log_path_in(&dir, None, None).unwrap();
        assert_eq!(picked, Some(dir.join("job_new.log")), "应该挑 mtime 最新的 .log 文件，且忽略非 .log 文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_log_path_in_returns_none_when_dir_has_no_logs() {
        let dir = temp_dir("resolve-empty");
        let picked = resolve_log_path_in(&dir, None, None).unwrap();
        assert_eq!(picked, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【2026-08-28 e2e-report 真机实测的真事故，本文件搬到 `report/upload.rs` 时原样保留】
    /// 挑日志的那一侧自己会建一份新 session 日志，mtime 必然是目录里最新的——不排除它，
    /// "挑 mtime 最新"会系统性地捡到自己（一份除了这次调用本身几乎什么都没记录的空日志）。
    /// 这正是"用户想补传上一次失败"这个最典型场景会撞上的 bug。
    #[test]
    fn resolve_log_path_in_excludes_its_own_session_log_even_if_it_is_the_newest() {
        let dir = temp_dir("resolve-exclude-self");
        std::fs::write(dir.join("sess_old_failure.log"), "上一次失败留下的日志").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let self_path = dir.join("sess_this_report_invocation.log");
        std::fs::write(&self_path, "这次调用自己的日志，几乎是空的").unwrap();

        // 不排除时会错误地挑中自己（mtime 更新）——反证这条测试真的在测有意义的行为。
        let without_exclusion = resolve_log_path_in(&dir, None, None).unwrap();
        assert_eq!(without_exclusion, Some(self_path.clone()), "不排除时应该（错误地）挑中最新的自己，用来对照下面排除后的正确行为");

        let with_exclusion = resolve_log_path_in(&dir, None, Some(&self_path)).unwrap();
        assert_eq!(with_exclusion, Some(dir.join("sess_old_failure.log")), "排除自己之后应该找到真正出问题的那次调用的日志");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_baseline_files_hashes_every_file_under_outputs() {
        let root = temp_dir("baseline");
        std::fs::create_dir_all(root.join(".forge/outputs")).unwrap();
        std::fs::write(root.join(".forge/outputs/app.apk"), b"apk-bytes").unwrap();
        std::fs::write(root.join(".forge/outputs/other.aar"), b"aar-bytes").unwrap();

        let files = collect_baseline_files(&root);
        assert_eq!(files.len(), 2);
        let apk = files.iter().find(|f| f.name == "app.apk").expect("应该包含 app.apk");
        assert_eq!(apk.size, 9);
        // sha256("apk-bytes") 的已知值，用真实哈希算法算出来锁定，不是编的。
        let expected = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"apk-bytes");
            h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        assert_eq!(apk.sha256, expected);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collect_baseline_files_returns_empty_when_outputs_dir_missing() {
        let root = temp_dir("baseline-missing");
        assert!(collect_baseline_files(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体】真实起一个假 manager，验证 `send` 真的打了 `POST /v1/reports`、body 是 gzip
    /// （能被 `bundle::extract_client_log` 读回原始日志内容）、job_id/hostname 有值时分别带
    /// `X-Forge-Job-Id`/`X-Forge-Client-Hostname`。
    #[tokio::test]
    async fn send_uploads_gzip_body_and_reports_success() {
        let root = temp_dir("send-success");
        let log_path = root.join("job_x1.log");
        std::fs::write(&log_path, "构建开始\n同步完成\n").unwrap();

        let seen_headers: std::sync::Arc<std::sync::Mutex<(Option<String>, Option<String>)>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let seen = seen_headers.clone();
                move |headers: HeaderMap, body: Bytes| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = (
                            headers.get("x-forge-job-id").and_then(|v| v.to_str().ok()).map(str::to_string),
                            headers.get("x-forge-client-hostname").and_then(|v| v.to_str().ok()).map(str::to_string),
                        );
                        let extracted = crate::report::bundle::extract_client_log(&body).expect("body 应该是能被解出 client.log 的 gzip 包");
                        assert_eq!(extracted, "构建开始\n同步完成\n", "上传的 client.log 内容应该跟本地日志文件一致");
                        (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_x1", "jobId": "job_x1", "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64})))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let req = UploadRequest {
            job_id: Some("job_x1"),
            log_path: &log_path,
            project_root: Some(&root),
            token: "proj-token-1",
            hostname: Some("mac-dev1"),
            endpoint_id: Some("ep_test1"),
            network_diagnosis: "LNP 自诊断：测试用结论",
        };
        let prepared = pack(&req).unwrap();
        let outcome = send(&req, prepared, &mgr, None).await.expect("上传不应该失败");
        let success = match outcome {
            Ok(s) => s,
            Err(f) => panic!("应该成功，实际 {}: {}", f.code(), f.detail()),
        };
        assert_eq!(success.report_id, "rep_x1");
        assert_eq!(success.job_id.as_deref(), Some("job_x1"));
        assert!(!success.retried_without_job, "manager 认这个 jobId 时不该发生退化重传");
        assert_eq!(
            *seen_headers.lock().unwrap(),
            (Some("job_x1".to_string()), Some("mac-dev1".to_string()))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【接缝判据】`pack` 必须把调用方跑出来的连通性自诊断文本**原样**带进上传的包里
    /// （`meta.json.network_diagnosis`）。
    ///
    /// ⚠️ 字面量**故意是个局部变量**、不复用常量：复用的话改常量会连带改掉断言，这条测试就
    /// 变成同义反复，永远绿。
    #[tokio::test]
    async fn pack_carries_the_network_diagnosis_into_the_uploaded_bundle() {
        let root = temp_dir("pack-network-diagnosis");
        let log_path = root.join("job_diag.log");
        std::fs::write(&log_path, "log\n").unwrap();

        let captured_body: std::sync::Arc<std::sync::Mutex<Vec<u8>>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let captured = captured_body.clone();
                move |body: Bytes| {
                    let captured = captured.clone();
                    async move {
                        *captured.lock().unwrap() = body.to_vec();
                        (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_diag", "jobId": "job_diag", "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64})))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let diagnosis = "LNP 自诊断：本用例专用的结论文本";
        let req = UploadRequest {
            job_id: Some("job_diag"),
            log_path: &log_path,
            project_root: Some(&root),
            token: "proj-token-1",
            hostname: None,
            endpoint_id: None,
            network_diagnosis: diagnosis,
        };
        let prepared = pack(&req).unwrap();
        let outcome = send(&req, prepared, &mgr, None).await.unwrap();
        assert!(outcome.is_ok(), "上传应该成功（假 manager 返回 201）");

        let body = captured_body.lock().unwrap().clone();
        let decoder = flate2::read::GzDecoder::new(&body[..]);
        let mut archive = tar::Archive::new(decoder);
        let mut meta_json = None;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy() == "meta.json" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut entry, &mut buf).unwrap();
                meta_json = Some(serde_json::from_str::<serde_json::Value>(&buf).unwrap());
            }
        }
        let meta_json = meta_json.expect("包里应该有 meta.json");
        assert_eq!(
            meta_json["network_diagnosis"], serde_json::json!(diagnosis),
            "上传的包里必须带上这次跑出来的诊断结论（否则排查者拿不到这台机器的连通性现场）"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【2026-08-28 e2e-report 真机实测的真事故】manager 不认识这次带的 jobId
    /// （`JOB_NOT_FOUND`）时，`send` 必须自动退化**不挂 jobId 重新上传一次**，不能让这份诊断
    /// 信息因为 jobId 无效就彻底白传——这正是"命令失败了想补传诊断"这个最典型场景当时会撞上
    /// 的第二条死路（第一条是 mtime 挑错文件）。
    #[tokio::test]
    async fn send_retries_without_job_id_when_manager_rejects_it_as_job_not_found() {
        let root = temp_dir("send-job-not-found-retry");
        let log_path = root.join("job_ghost.log");
        std::fs::write(&log_path, "从来没有真正提交成功过的 job 留下的日志\n").unwrap();

        let seen_job_id_headers: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let seen = seen_job_id_headers.clone();
                move |headers: HeaderMap, body: Bytes| {
                    let seen = seen.clone();
                    async move {
                        let job_id_header = headers.get("x-forge-job-id").and_then(|v| v.to_str().ok()).map(str::to_string);
                        seen.lock().unwrap().push(job_id_header.clone());
                        if job_id_header.is_some() {
                            (StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "job 不存在或不属于当前 project: job_ghost", "code": "JOB_NOT_FOUND"}))).into_response()
                        } else {
                            // 重试（不带 jobId）应该成功——`extract_client_log` 能验证 body 确实是
                            // 同一份内容，不是重试时不小心传了个空包。
                            let extracted = crate::report::bundle::extract_client_log(&body).expect("重试的 body 也应该是能解出 client.log 的合法 gzip 包");
                            assert_eq!(extracted, "从来没有真正提交成功过的 job 留下的日志\n", "重试应该带着跟第一次完全相同的日志内容，不是一份阉割过的");
                            (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_retry", "jobId": null, "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64}))).into_response()
                        }
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let req = UploadRequest {
            job_id: Some("job_ghost"),
            log_path: &log_path,
            project_root: Some(&root),
            token: "proj-token-1",
            hostname: None,
            endpoint_id: None,
            network_diagnosis: "结论",
        };
        let prepared = pack(&req).unwrap();
        let success = match send(&req, prepared, &mgr, None).await.unwrap() {
            Ok(s) => s,
            Err(f) => panic!("退化重传不应该失败，实际 {}: {}", f.code(), f.detail()),
        };
        assert!(success.retried_without_job, "这条路径必须把「退化重传发生过」这个事实带出去");
        assert_eq!(success.job_id, None, "服务端真正落库的是「没挂 jobId」那份");

        let seen = seen_job_id_headers.lock().unwrap();
        assert_eq!(seen.as_slice(), [Some("job_ghost".to_string()), None], "应该先带 jobId 试一次，被拒后再不带 jobId 重试一次，不是别的顺序或次数");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体】没有 jobId 时上传成功的 `job_id` 必须是 `None`，不能发明一个出来。
    #[tokio::test]
    async fn send_succeeds_without_job_id_when_uploading_a_report_that_has_no_job() {
        let root = temp_dir("send-no-job");
        let log_path = root.join("sess_orphan.log");
        std::fs::write(&log_path, "register 失败留下的日志\n").unwrap();

        let seen_job_id_header: std::sync::Arc<std::sync::Mutex<Option<String>>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let seen = seen_job_id_header.clone();
                move |headers: HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = headers.get("x-forge-job-id").and_then(|v| v.to_str().ok()).map(str::to_string);
                        (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_orphan", "jobId": null, "sizeBytes": 10, "createdAt": 1_700_000_000_u64})))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let req = UploadRequest {
            job_id: None,
            log_path: &log_path,
            project_root: None,
            token: "proj-token-1",
            hostname: None,
            endpoint_id: None,
            network_diagnosis: "结论",
        };
        let prepared = pack(&req).unwrap();
        let success = send(&req, prepared, &mgr, None).await.unwrap().expect("上传不应该失败");
        assert_eq!(success.job_id, None);
        assert_eq!(seen_job_id_header.lock().unwrap().as_deref(), None, "没有 jobId 时不该发明一个出来");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 传输层失败（连不上）落 `UploadFailure::Transport`，且**带上底层原因**。
    /// 用端口 0 制造确定性的连接失败（跟 `status.rs` 测试同一个手法），不依赖时序。
    #[tokio::test]
    async fn send_reports_transport_failure_with_the_underlying_reason() {
        let root = temp_dir("send-network-failure");
        let log_path = root.join("job_net.log");
        std::fs::write(&log_path, "log").unwrap();
        let mgr = ManagerClient::new("http://127.0.0.1:0");

        let req = UploadRequest {
            job_id: Some("job_net"),
            log_path: &log_path,
            project_root: Some(&root),
            token: "proj-token-1",
            hostname: None,
            endpoint_id: None,
            network_diagnosis: "结论",
        };
        let prepared = pack(&req).unwrap();
        let failure = send(&req, prepared, &mgr, None)
            .await
            .expect("网络失败不该让 send 本身返回 Err")
            .expect_err("连不上必须是失败");
        assert_eq!(failure.code(), "network");
        assert!(
            failure.detail().contains("上传诊断报告失败"),
            "必须带上底层原因（界面上要原样显示给用户，不能只有一句「失败了」）: {}",
            failure.detail()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 413 / 507 / 503 必须分成三类，**不能落进同一个兜底**——它们的下一步动作完全不同
    /// （改成小包 / 等维护者清理 / 服务端配置问题），合并成一个"上传被拒绝"会让用户照着
    /// 错的那一条去试。
    #[tokio::test]
    async fn send_classifies_413_507_and_503_as_three_different_failures() {
        let root = temp_dir("send-rejected-kinds");
        let log_path = root.join("job_kinds.log");
        std::fs::write(&log_path, "log").unwrap();

        async fn failure_for(status: StatusCode, code: &str) -> UploadFailure {
            let root = temp_dir("send-rejected-kind");
            let log_path = root.join("job_kind.log");
            std::fs::write(&log_path, "log").unwrap();
            let code = code.to_string();
            let router = Router::new().route(
                "/v1/reports",
                post(move || {
                    let code = code.clone();
                    async move { (status, Json(serde_json::json!({"error": "拒绝", "code": code}))) }
                }),
            );
            let base = spawn(router).await;
            let mgr = ManagerClient::new(base);
            let req = UploadRequest {
                job_id: None,
                log_path: &log_path,
                project_root: Some(&root),
                token: "proj-token-1",
                hostname: None,
                endpoint_id: None,
                network_diagnosis: "结论",
            };
            let prepared = pack(&req).unwrap();
            let failure = send(&req, prepared, &mgr, None).await.unwrap().expect_err("这几种都是确定性拒绝");
            let _ = std::fs::remove_dir_all(&root);
            failure
        }

        assert_eq!(failure_for(StatusCode::PAYLOAD_TOO_LARGE, "REPORT_TOO_LARGE").await.code(), "413");
        assert_eq!(failure_for(StatusCode::INSUFFICIENT_STORAGE, "REPORT_STORAGE_FULL").await.code(), "507");
        assert_eq!(failure_for(StatusCode::SERVICE_UNAVAILABLE, "REPORT_STORAGE_UNCONFIGURED").await.code(), "503");
        // 对照：没见过的 4xx 落兜底，**不能被算进上面任何一类**（否则界面会显示一个具体的、
        // 但不对的原因，用户照着做还是失败）。
        assert_eq!(failure_for(StatusCode::FORBIDDEN, "SOMETHING_NEW").await.code(), "rejected");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体】`progress` 传进来时，`sent` 必须真的随发送增长，且终值等于包长。
    ///
    /// ⚠️ 这条测的是**本层与 `api::manager` 的接缝**：`pack` 不知道进度、`upload_report` 不带
    /// 进度，只有两边接上才会动。写死一个常量或忘传 `progress` 都会红。
    #[tokio::test]
    async fn send_advances_the_progress_counter_and_ends_at_the_bundle_size() {
        let root = temp_dir("send-progress");
        let log_path = root.join("job_progress.log");
        // 造一份足够大的日志，让它超过一个 `UPLOAD_CHUNK`（否则整包只喂一块，测不出"边发边走"）。
        std::fs::write(&log_path, "x".repeat(3 * 1024 * 1024)).unwrap();

        let router = Router::new().route(
            "/v1/reports",
            post(|body: Bytes| async move {
                (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_p", "jobId": null, "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64})))
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let req = UploadRequest {
            job_id: None,
            log_path: &log_path,
            project_root: None,
            token: "proj-token-1",
            hostname: None,
            endpoint_id: None,
            network_diagnosis: "结论",
        };
        // 打包阶段：`total` 还是 0（"还不知道要发多少"）——界面据此显示"打包中"而不是 0%。
        let prepared = pack(&req).unwrap();
        let bundle_size = prepared.size_bytes();
        let progress = std::sync::Arc::new(UploadProgress::default());
        assert_eq!(progress.total(), 0, "还没开始发的时候 total 必须是 0，不能先写一个预估数");

        send(&req, prepared, &mgr, Some(progress.clone())).await.unwrap().expect("上传不应该失败");

        assert_eq!(progress.total(), bundle_size, "total 必须是这次真正发出去的那个包的大小");
        assert_eq!(progress.sent(), bundle_size, "发完之后 sent 必须等于包长（少一块就是丢字节，多一块就是重复计数）");

        let _ = std::fs::remove_dir_all(&root);
    }
}
