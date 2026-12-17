//! 构建容器的启动恢复（32 号 §五）。
//!
//! # 这一半解决什么
//!
//! runner 进程死了（部署 / OOM / 宿主异常），而容器还活着：`docker run --rm` 的容器不会因为
//! runner 退出就消失，计划路径那个常驻容器更不会。它们继续占着内存与 CPU，manager 侧那个 job
//! 却早已被判死。**而且不清理不会有任何东西报错**——机器上只是慢慢攒着一堆 `forge-build-*`，
//! 直到哪天有人发现"这台机器上怎么这么多容器在跑"（32 号 §4.4 记过同型：第一版 `run_plan`
//! 只在失败分支清理，成功的计划攒了 16 个容器）。
//!
//! # 归属的唯一依据是标签，不是容器名
//!
//! 扫描**只**按 `forge.runner=<本 runner 的 runnerId>` 过滤（标签由
//! `container::build_container_labels` 打，两条路径同一个来源）。这条边界是硬的：
//!
//! 🔴 **不按 `forge-build-` 名字前缀扫、更不按 `docker ps -a` 全量扫。** 名字前缀不能证明
//! 容器属于谁——另一个 runner 的容器可能同名同前缀，而**误杀别人的在跑构建比漏清一个更糟**。
//! 27 §5.3 那句"同 boot 且无法证明归属时阻断而不盲杀"，在 docker 路径上就落成这一条：
//! **看不到自己的标签就不动它**。归属可证（标签是我们自己写上去的）时，清理才是安全的。
//!
//! # 本地记录在这里做什么（以及为什么它比 27 §5.4 简单）
//!
//! 27 号 host 路径需要 `intent` → `may-have-started` → `completion-received` → … 这样一串
//! 阶段词，因为**一个 PGID 是不是"还活着/曾经活过"无法从编号本身证明**（PID 会被复用），
//! 只能靠本地记录去推断它有可能启动过。docker 不一样：**容器本身就是状态**，
//! daemon 是它的权威来源，标签能确证归属，`docker ps -a` 能确定它还在不在。
//!
//! ⇒ 所以本地记录在这里**折叠成两态**（在飞 / 已归档），而不是逐字照抄 27 的六个词：
//! 它要回答的只有一个问题——"这次 execution 是不是还没走完"，用来把扫到的容器分成
//! 「上次中断的 execution」（有记录）与「纯残留」（无记录）两档，写进审计日志。
//! 这个折叠是**有意的**，见 27 §5.4 原话"实现可调整编码"。
//!
//! ⚠️ **本模块只做到"清理 + 审计 + 响亮"**。27 §六 的 manager 侧 recovery 协议
//! （`recoveryReport` / `recovery-required` 阻断 / `JOB_RECOVERY_BLOCKED`）**整个还没实现**
//! ——2026-09-12 全仓 grep `manager/src` 零命中。在那之前，"清理未确认"这种状态没有地方可报，
//! 本模块的做法是**让调用方无法继续注册**（返回 `Err`），由 main.rs 退避重试并持续打错误日志：
//! 宁可这台机器不上线（明确可查），也不要它上线后"永远接不成活"（27 §6.2 要防的那种）。
//!
//! # 不自动重放任何业务步骤
//!
//! 27 §5.4：before 下载、安装、发请求都可能已经有副作用，不能假设幂等。所以这里是**只清容器、
//! 不碰 job**：不可能出现"恢复把某个 job 又跑了一遍"。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::fs;

use super::docker_api::{ContainerSummary, DockerApi};

/// 本地在飞记录的版本号。**不认识的值必须被当作"读不懂"而不是"当成新版本文档解析"**
/// （27 §5.4：未知版本要有明确诊断）。
const RECORD_VERSION: u32 = 1;

fn record_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.recovery.json"))
}

fn record_tmp_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.recovery.json.tmp"))
}

const RECORD_SUFFIX: &str = ".recovery.json";

/// 每条**在飞** execution 一份的本地记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    pub version: u32,
    pub job_id: String,
    pub execution_id: String,
    pub runner_id: String,
    /// 容器名（`forge-build-<jobId>`）——恢复时用它把"扫到的容器"与"记录"对上。
    pub container_name: String,
    /// 写入时刻（unix ms）。只用于审计与人工排障，**任何逻辑都不靠它做判断**
    /// （27 §6.1：新鲜度判断用接收方时间，不做两机时钟相减）。
    pub written_at_ms: u64,
}

impl ExecutionRecord {
    /// 造一条"这次 execution 正在飞"的记录。走这个构造器而不是让调用方逐字段填：
    /// `version` 必须是**本二进制写出去的那个**（调用方自己去引 `RECORD_VERSION` 的话，
    /// 改名/加版本时两边会各改各的），容器名的拼法也只有一处。
    pub fn in_flight(job_id: &str, execution_id: &str, runner_id: &str) -> Self {
        Self {
            version: RECORD_VERSION,
            job_id: job_id.to_string(),
            execution_id: execution_id.to_string(),
            runner_id: runner_id.to_string(),
            container_name: format!("forge-build-{job_id}"),
            written_at_ms: super::now_millis(),
        }
    }
}

/// 标记"这次 execution 正在飞"：**必须在容器可能被创建之前写**，否则崩溃窗口里
/// "有容器、无记录"会退化成"纯残留"，丢掉"上次中断的是哪个 job"这条审计信息。
///
/// 原子写（临时文件 + 同目录 rename），跟 `pending_result::persist` 同一个理由与同一个形态
/// ——半截 JSON 比"文件不存在"更难处理，而这段窗口恰好是崩溃高发区。
pub async fn mark_in_flight(log_dir: &Path, record: &ExecutionRecord) -> Result<()> {
    fs::create_dir_all(log_dir)
        .await
        .with_context(|| format!("创建日志目录失败: {}", log_dir.display()))?;
    let raw = serde_json::to_vec_pretty(record).context("序列化 recovery 记录失败")?;
    let tmp = record_tmp_path(log_dir, &record.job_id);
    fs::write(&tmp, raw)
        .await
        .with_context(|| format!("写入 recovery 记录临时文件失败: job_id={}", record.job_id))?;
    fs::rename(&tmp, record_path(log_dir, &record.job_id))
        .await
        .with_context(|| format!("重命名 recovery 记录失败: job_id={}", record.job_id))
}

/// execution 走完了（无论成功、失败还是取消）⇒ 不再需要这份在飞记录。
///
/// ⚠️ 调用时机必须是"容器已经确认消失之后"，不能是"函数要返回了"——后者会把这层保护变成
/// 装饰：记录一旦提前删掉，下次启动扫到残留容器时就只剩"无记录"这一档，看起来像纯残留。
/// 两条路径的容器消失点：单发是 `docker run --rm` 的进程返回，计划路径是 `cleanup()` 之后。
pub async fn clear(log_dir: &Path, job_id: &str) {
    match fs::remove_file(record_path(log_dir, job_id)).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(job_id, error = %err, "删除 recovery 在飞记录失败（非文件不存在）；下次启动会把它当成一条未走完的 execution 重新审计一遍，不会造成错误清理")
        }
    }
}

/// 读一条记录。**坏 JSON / 不认识的版本都不当"没有记录"处理**——那样会把一条"上次中断"降级成
/// "纯残留"，悄悄丢掉审计信息。返回 `Err` 让调用方报出来（27 §5.4：坏 JSON、未知版本都要有
/// 明确诊断，"按正常顺序不该发生"不是忽略它的理由）。
pub async fn read_record(log_dir: &Path, job_id: &str) -> Result<Option<ExecutionRecord>> {
    let path = record_path(log_dir, job_id);
    let raw = match fs::read(&path).await {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("读取 recovery 记录失败: {}", path.display())),
    };
    let record: ExecutionRecord = serde_json::from_slice(&raw)
        .with_context(|| format!("recovery 记录不是合法 JSON（不当作'没有记录'处理）: {}", path.display()))?;
    if record.version != RECORD_VERSION {
        anyhow::bail!(
            "recovery 记录版本不认识（文件里是 {}，本二进制只认 {RECORD_VERSION}）: {}",
            record.version,
            path.display()
        );
    }
    Ok(Some(record))
}

/// 扫出**全部**在飞记录。坏文件不让整次扫描失败（那是"一条坏记录让机器再也起不来"），
/// 但每一条都单独报出来。
pub async fn list_in_flight(log_dir: &Path) -> Vec<ExecutionRecord> {
    let mut out = Vec::new();
    let mut entries = match fs::read_dir(log_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return out,
        Err(err) => {
            tracing::error!(error = %err, dir = %log_dir.display(), "读取日志目录失败，本次无法对账本地在飞记录（容器清理不受影响）");
            return out;
        }
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(job_id) = name.strip_suffix(RECORD_SUFFIX) else { continue };
        match read_record(log_dir, job_id).await {
            Ok(Some(record)) => out.push(record),
            Ok(None) => {}
            Err(err) => tracing::error!(job_id, error = %format!("{err:#}"), "一条 recovery 记录读不出来（已跳过，不因此中断整次扫描）"),
        }
    }
    out
}

/// 一次启动恢复的审计结果。**每一条都要进日志**——这份东西存在的意义就是"清理发生了，而且能
/// 说出清了谁"，只记一个总数等于把审计又变回"什么都不响"。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// 扫到并清理掉的容器：`(容器名, 关联的 job_id, 容器当时的状态)`。
    pub cleaned: Vec<CleanedContainer>,
    /// 有记录、但容器已不在 ⇒ 上次那条 execution 的容器自己没了（或从没建起来过）。
    /// 记录被归档，这一项是条数。
    pub archived_records: usize,
    /// 扫到的容器**没有**对应记录（纯残留）——单独计数，因为它的成因与"上次中断"不同。
    pub containers_without_records: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanedContainer {
    pub name: String,
    /// 容器标签里的 `forge.job`——关联到 execution 的那一项。缺失就是 `None`
    /// （理论上不该发生：标签是我们自己打的；真缺了就如实报缺，不编）。
    pub job_id: Option<String>,
    /// daemon 报的当时状态（`running` / `exited` …）——"它当时还在跑吗"是这条审计里最有用的一格。
    pub state: String,
}

/// 启动恢复（32 号 §五）：**注册/首次心跳之前**跑，清理上次留下的构建容器。
///
/// 返回 `Err` 表示"归属或状态无法确证"（daemon 不可达、或 `rm -f` 之后容器仍能被查到）。
/// 调用方**必须据此拒绝继续注册/领活**并在退避后重试——27 §6.2 要防的正是"在线但永远接不成活"。
/// 本仓库的 manager 还没有 recovery 协议（27 §六 未实现），所以这里没有"上报阻断"可做，
/// 只能本地拦住（见本模块文件头）。
///
/// 🔴 **绝不按名字前缀或全量 `docker ps` 去杀**：只枚举带 `forge.runner=<本 runner>` 标签的
/// 容器（见文件头"归属的唯一依据"）。
pub async fn recover_on_startup(
    api: &DockerApi,
    runner_id: &str,
    log_dir: &Path,
) -> std::result::Result<RecoveryReport, String> {
    let label = format!("forge.runner={runner_id}");
    let records = list_in_flight(log_dir).await;

    let containers = api
        .list_containers_by_label(&label)
        .await
        .map_err(|err| format!("按标签 {label} 枚举本 runner 名下的容器失败（归属与状态未知）: {err}"))?;

    let mut report = RecoveryReport::default();
    for container in &containers {
        let name = container_name(container);
        let job_id = job_id_from_labels(container);
        report.cleaned.push(CleanedContainer {
            name: name.clone(),
            job_id: job_id.clone(),
            state: container.state.clone(),
        });
        if job_id.as_deref().is_none_or(|job| !records.iter().any(|r| r.job_id == job)) {
            report.containers_without_records += 1;
        }
    }

    // 先全部删掉，再**统一重新枚举一次**确认它们真的没了。`rm -f` 返回 200 不代表容器消失
    // （32 号 §五 第 3 条点名要求判"rm 后仍能查到"这个反例）。
    for container in &containers {
        let name = container_name(container);
        api.remove_container(&name, true, true)
            .await
            .map_err(|err| format!("清理残留容器 {name} 失败（归属与状态未知，不继续注册）: {err}"))?;
    }
    let remaining = api
        .list_containers_by_label(&label)
        .await
        .map_err(|err| format!("清理后重新枚举容器失败（无法确认清理是否生效）: {err}"))?;
    if !remaining.is_empty() {
        let names: Vec<String> = remaining.iter().map(container_name).collect();
        return Err(format!(
            "docker rm -f 之后仍能查到本 runner 名下的容器 {names:?}——清理未确认。\
             归属与状态未知时不能假装恢复完成（32 号 §五 第 3 条）"
        ));
    }

    // 容器都确认消失了 ⇒ 所有在飞记录都可以归档。**顺序不能反**：先删记录再验容器，
    // 中间崩溃一次就永远不知道"那些容器是谁的"。
    for record in &records {
        clear(log_dir, &record.job_id).await;
        report.archived_records += 1;
    }

    Ok(report)
}

/// 取容器名。daemon 的 `Names` 每项带一个前导 `/`，去掉它——日志里出现 `/forge-build-x`
/// 会让人以为容器名真的带斜杠。
fn container_name(container: &ContainerSummary) -> String {
    container
        .names
        .first()
        .map(|n| n.trim_start_matches('/').to_string())
        .unwrap_or_else(|| container.id.clone())
}

/// 把容器标签读成"这次 execution 是谁"——`forge.build-<jobId>` 这个名字是我们的约定，
/// 但**恢复判断一律以标签为准**（名字可以被 `--name` 之外的任何东西改，标签不会）。
pub fn job_id_from_labels(container: &ContainerSummary) -> Option<String> {
    container
        .labels
        .as_ref()
        .and_then(|labels| labels.get("forge.job"))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(job_id: &str) -> ExecutionRecord {
        ExecutionRecord {
            version: RECORD_VERSION,
            job_id: job_id.to_string(),
            execution_id: format!("exe_{job_id}"),
            runner_id: "run_recoverytest0001".to_string(),
            container_name: format!("forge-build-{job_id}"),
            written_at_ms: 1_700_000_000_000,
        }
    }

    fn tmp_dir(case: &str) -> PathBuf {
        std::env::temp_dir().join(format!("forge-recovery-{case}-{}", std::process::id()))
    }

    /// 记录往返 + 清掉之后读不到。最基础的一条，但它盖住了"文件名约定"这个两边都要用的东西
    /// ——写与读各拼一次文件名的话，测试会过、恢复会静默扫不到。
    #[tokio::test]
    async fn record_round_trips_and_clears() {
        let dir = tmp_dir("roundtrip");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let record = sample_record("job_rec0001");

        mark_in_flight(&dir, &record).await.expect("写在飞记录应成功");
        assert_eq!(
            read_record(&dir, "job_rec0001").await.expect("读记录不该报错"),
            Some(record.clone()),
            "写进去什么就要读出来什么"
        );
        assert_eq!(list_in_flight(&dir).await, vec![record.clone()], "扫描要能扫到它");

        clear(&dir, "job_rec0001").await;
        assert_eq!(read_record(&dir, "job_rec0001").await.unwrap(), None);
        assert!(list_in_flight(&dir).await.is_empty(), "清掉之后扫描不该再有它");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 🔴 **坏 JSON 不能被当成"没有记录"**。两者在恢复里的后果完全不同：前者是"读不懂，
    /// 需要人来看看"，后者是"这条 execution 从没开始过"——把前者降级成后者会静默丢掉
    /// "上次中断的是哪个 job"这条审计信息（27 §5.4 点名要求坏 JSON 有明确诊断）。
    #[tokio::test]
    async fn a_corrupt_record_is_an_error_not_a_missing_record() {
        let dir = tmp_dir("corrupt");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(record_path(&dir, "job_broken01"), b"{ this is not json").unwrap();

        assert!(
            read_record(&dir, "job_broken01").await.is_err(),
            "坏 JSON 必须报错；返回 Ok(None) 会让它冒充'从没开始过的 execution'"
        );
        assert!(
            list_in_flight(&dir).await.is_empty(),
            "扫描跳过坏文件（不让一条坏记录挡住整次启动），但它已经在上面的读取里被单独报出来了"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 不认识的版本同样不能"当成新版本硬解析"——旧 runner 读新记录、或反过来，都该停下来报错，
    /// 而不是猜字段。
    #[tokio::test]
    async fn an_unknown_record_version_is_rejected() {
        let dir = tmp_dir("version");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        std::fs::create_dir_all(&dir).unwrap();
        let mut record = sample_record("job_future001");
        record.version = RECORD_VERSION + 1;
        std::fs::write(record_path(&dir, "job_future001"), serde_json::to_vec(&record).unwrap()).unwrap();

        let err = read_record(&dir, "job_future001").await.expect_err("未来版本必须被拒绝");
        assert!(
            format!("{err:#}").contains("版本不认识"),
            "报错要说清楚是版本问题，实际: {err:#}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 容器名取自 daemon 的 `Names`，带前导 `/`——去掉它。这条看着琐碎，但**恢复时是用它去
    /// 删容器的**：留着斜杠，`DELETE /containers//forge-build-x` 是一个完全不同的请求。
    #[test]
    fn container_name_strips_the_leading_slash_daemon_adds() {
        let summary = ContainerSummary {
            id: "abc123".to_string(),
            names: vec!["/forge-build-job_x".to_string()],
            state: "exited".to_string(),
            labels: None,
        };
        assert_eq!(container_name(&summary), "forge-build-job_x");
        let no_names = ContainerSummary {
            id: "abc123".to_string(),
            names: vec![],
            state: "exited".to_string(),
            labels: None,
        };
        assert_eq!(
            container_name(&no_names),
            "abc123",
            "daemon 没给名字时退回 id，不能变成空字符串去删一个不存在的路径"
        );
    }
}

/// 对着**真 daemon** 的验收（32 号 §五 里本机跑得动的部分）。
///
/// 为什么必须活体：本模块的全部结论都是"daemon 上还剩什么"——用 mock 测等于把"我以为
/// `rm -f` 会让它消失"再确认一遍，而 32 号 §五 第 3 条点名要防的恰恰就是那个反例
/// （`rm -f` 之后仍能查到）。daemon 不可达时**打印带 SKIP 的整行并说明原因**，不静默通过
/// （静默跳过与通过一模一样，复核要 `--nocapture` 看这行）。
#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::exec::docker_api::CreateContainerRequest;

    /// 自检/恢复类用例共用的镜像：与 `docker_plan` 的活体测试同一个默认（本机缓存过）。
    fn test_image() -> String {
        std::env::var("FORGE_TEST_DOCKER_IMAGE").unwrap_or_else(|_| "alpine:3.19".to_string())
    }

    async fn api_or_skip(case: &str) -> Option<DockerApi> {
        let api = DockerApi::default();
        if let Err(err) = api.version().await {
            eprintln!("SKIP [{case}]：docker daemon 不可达（socket={}）—— {err}", api.socket_path().display());
            return None;
        }
        Some(api)
    }

    /// 建一个**已创建但没启动**的容器，带指定标签。不启动是刻意的：`docker ps -a` 一样能查到它
    /// （恢复扫的是 `all=1`），而"没启动的容器"恰好是"runner 在 `docker run` 之前就死了"
    /// 那种残留的形态。`sleep infinity` 只是为了它一旦被启动也有个能撑住的东西。
    async fn create_labeled(api: &DockerApi, name: &str, labels: Vec<(String, String)>) -> Result<(), String> {
        let _ = api.remove_container(name, true, true).await;
        let req = CreateContainerRequest {
            image: test_image(),
            cmd: vec!["sleep".to_string(), "infinity".to_string()],
            entrypoint: None,
            env: Vec::new(),
            working_dir: None,
            user: None,
            labels: labels.into_iter().collect(),
            host_config: Default::default(),
        };
        api.create_container(name, &req).await.map_err(|e| format!("{e}"))?;
        Ok(())
    }

    fn missing_image(err: &str) -> bool {
        err.contains("No such image") || err.contains("no such image") || err.contains("404")
    }

    /// 🔴 **本模块最重要的一条**：恢复**只**清带自己 `forge.runner` 标签的容器，
    /// 另一个 runner 的容器**一个都不许碰**（27 §5.3"无法证明归属时阻断而不盲杀"在 docker
    /// 路径上的落地）。同时验：`rm -f` 是真的生效（清理后重新枚举查不到），以及
    /// "有记录、无容器"的陈旧记录被归档。
    #[tokio::test]
    async fn live_recovery_cleans_only_its_own_labeled_containers_and_leaves_others_alone() {
        let Some(api) = api_or_skip("recovery").await else { return };
        let mine = format!("forge-recoverytest-mine-{}", std::process::id());
        let foreign = format!("forge-recoverytest-foreign-{}", std::process::id());
        let our_runner = "run_recoverylivetest01";
        let other_runner = "run_otherrunnerlive01";

        if let Err(err) = create_labeled(&api, &mine, crate::exec::container::build_container_labels(our_runner, "job_live_rec01")).await {
            if missing_image(&err) {
                eprintln!("SKIP [recovery]：本机没有 {} 镜像，先 `docker pull {}`（{err}）", test_image(), test_image());
                return;
            }
            panic!("创建测试容器失败: {err}");
        }
        // 🔴 反证的前置：另一个 runner 的容器必须真的建出来了——否则"它没被清掉"这条断言
        // 毫无意义（它压根不存在，也永远查不到）。
        create_labeled(&api, &foreign, crate::exec::container::build_container_labels(other_runner, "job_live_rec02"))
            .await
            .unwrap_or_else(|e| panic!("创建对照容器失败: {e}"));
        assert!(
            api.list_containers_by_label(&format!("forge.runner={other_runner}")).await.unwrap().iter().any(|c| container_name(c) == foreign),
            "对照容器必须先真的存在，否则下面'它还在'那条断言是空的"
        );

        // 一条"有记录、无容器"的陈旧记录（模拟 runner 在 `docker run` 之前就死了）
        let log_dir = std::env::temp_dir().join(format!("forge-recovery-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&log_dir);
        let stale = ExecutionRecord::in_flight("job_stale_rec01", "exe_job_stale_rec01", our_runner);
        mark_in_flight(&log_dir, &stale).await.expect("写在飞记录应成功");

        let report = recover_on_startup(&api, our_runner, &log_dir).await.expect("恢复应当通过");

        // ① 自己的容器被清掉，且**真的**查不到了（`rm -f` 返回成功不等于消失）
        assert_eq!(report.cleaned.len(), 1, "只应该扫到 1 个自己的容器，实际: {report:?}");
        assert_eq!(report.cleaned[0].name, mine);
        assert_eq!(report.cleaned[0].job_id.as_deref(), Some("job_live_rec01"), "审计要能说出清的是哪个 job");
        assert!(
            api.list_containers_by_label(&format!("forge.runner={our_runner}")).await.unwrap().is_empty(),
            "清理后按自己的标签必须查不到任何容器"
        );

        // ② 别人的容器**一个都没碰**（这条是"不盲杀"的判据）
        let foreign_after = api.list_containers_by_label(&format!("forge.runner={other_runner}")).await.unwrap();
        assert!(
            foreign_after.iter().any(|c| container_name(c) == foreign),
            "另一个 runner 的容器被误杀了——恢复的边界必须是标签，不是名字前缀（实际剩: {foreign_after:?}）"
        );

        // ③ 陈旧记录被归档
        assert_eq!(report.archived_records, 1, "有记录无容器 ⇒ 归档，实际: {report:?}");
        assert_eq!(read_record(&log_dir, "job_stale_rec01").await.unwrap(), None, "归档之后不该还读得到");

        let _ = api.remove_container(&foreign, true, true).await;
        let _ = std::fs::remove_dir_all(&log_dir);
    }
}
