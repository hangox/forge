//! 同一工作目录的**并发构建门禁**（TODO.md A 档，2026-09-09；方向当天二次定稿）。
//!
//! **意图（先讲这个，否则下面的取舍看不懂）**：**同一工作目录不并发构建**——第二次提交时
//! 拦住、不提交，并把下一步明确写出来。这样"两个构建的产物拉回同一个本地路径互相覆盖"
//! 这一类问题**结构性消失**，而不是每个症状各打一个点状补丁。
//!
//! ⚠️ **作用域**：**只覆盖 `forge run` 这一条路径**——`forge pull`、`forge run --detach`、
//! `forge attach` 都不在内（`grep build_registry cli/pull.rs cli/attach.rs` 均为空）。
//! 换句话说：**同一目录不再有并发的 `forge run`**，但"产物被覆盖"这件事并没有被彻底消灭，
//! 只是不再由并发 `forge run` 引起。别把这条读成"覆盖问题已经没有了"（见下面"判活"一节）。
//!
//! **为什么是"拦"而不是"提醒"**（2026-09-09 实测推翻上一版方案）：本地直接跑 gradle 同样
//! 并发覆盖——两个 gradle 的构建区间完全重叠、最终产物只剩后写的那份、B 的 18 行日志里
//! 提到 wait/lock/concurrent 的 0 行，`.gradle/` 下 5 把锁全是细粒度缓存锁而非整构建互斥。
//! ⇒ "知情但仍然覆盖"价值有限。用户拍板：**同目录不并发，提示用户可以取消前一个再开始新的**。
//!
//! **三个设计点**：
//! 1. **fail-open**：注册表读不出/损坏 ⇒ **放行**并响一声。一个损坏的状态文件让人完全
//!    无法构建，代价远大于偶尔漏拦。
//! 2. **提交窗口互斥**：从"读注册表"到"登记自己"之间必须互斥，否则两个几乎同时启动的
//!    `forge run` 会双双通过检查——而那正是本任务要解决的现场（3 路并发提交）。
//! 3. **不自动取消**：用户要的是"提示可以取消"，不是替他决定。
//!
//! **不做什么**：不改产物落盘路径（`.forge/outputs/<relativePath>` 同时是"用户拿产物的
//! 默认位置"和"APK 差量拉取的基线缓存"，按 job 分家会 ×N 吃盘并废掉 262 倍加速的差量，
//! 见 `docs/verification/14`）；不改协议（`replaceJobId` 仍是单个 id，改成数组是协议变更）。
//!
//! **落点**：`.forge/state/builds.json`（`docs/design/20` §7.2 定的项目本地状态目录，跟
//! `hooks/journal.rs` 的 `.forge/state/hooks/` 是同一棵树的兄弟目录，不新造一个位置）。
//! `.forge/.gitignore` 是白名单形态（`*` + `!.gitignore` + `!config.toml`），`state/` 自动被忽略。
//!
//! **为什么门禁必须配一张注册表、而不是只读 `state/<hash>.toml` 的 `last_job_id`**：
//! 那个字段只记**最后一个**提交。存量状态下可能已经并发了 3 个（2026-09-09 现场就是），
//! 只认 `last_job_id` 会变成"拦住你 → 你按提示 `--replace` 取消掉那一个 → 另外两个还在
//! → 门禁又拦住你"的死循环。注册表记**全部**活跃 job，所以提示里能把每一个都列出来、
//! 各给一条 `forge cancel <job_id>`。
//!
//! # 判活：flock 判的是「另一个本地客户端进程还在吗」，**不是「另一个构建还在跑吗」**
//!
//! 每条记录都配一把**这个进程独占持有的 flock**（`.forge/state/builds/<job_id>.lock`），
//! 进程活着就持有、退出（含被 SIGKILL）由内核自动释放。"本地还有别的构建吗"因此被定义成
//! **"那把锁现在被别人持有吗"**——`flock` 的互斥单位是打开的文件描述，**与 pid 无关**。
//!
//! 🔴 **这是本模块最主要的已知假阴性**（2026-09-09 reviewer 与 team-lead 共同确认，
//! **本批有意不做**）：门禁真正要问的是"那个**构建**还在跑吗"，而 flock 只能回答"那个
//! **本地客户端进程**还在吗"。两条明确的豁免：
//! - **`forge run --detach`**：提交完就退出进程，构建在远端继续跑——锁已释放 ⇒ 记录判为
//!   "已结束" ⇒ 门禁看不见它。而 `--detach` 恰恰是想并发的人最可能用的方式。
//! - **`forge attach`**：detach 出去的构建被 attach 接管回来后，attach **完全不碰本模块**
//!   （`grep build_registry cli/attach.rs` 为空）⇒ 门禁照样看不见。
//!
//! **为什么本批不修**：detach 流程里真正写产物的是**用户后来显式跑的 `forge pull`**，而
//! `forge pull` 根本不在门禁里（`grep build_registry cli/pull.rs` 为空）——把判活来源换成
//! manager 也**挡不住那条路径**，却要为此把门禁挂上"manager 必须可达"的长期成本。
//! ⇒ 要真收口，得先决定 `pull` 要不要进门禁；在那之前，换判活来源是花在不覆盖的那条路径上。
//! （本地另有一个免费的"判死"信号：`~/.forge/history/<jobId>/meta.json` 的 `status` 终态，
//! 见 `ide/file_sink.rs:235-259`——它只能证明"死"、不能证明"活"，本批未用。）
//!
//! **放弃的做法：只看 pid 是否存活。** pid 会被操作系统复用，单看"pid 还活着"会把**别人的
//! 无关进程**当成自己的构建，凭空报出不存在的并发；反过来，一个已经退出的构建，它的 pid
//! 被新进程占用后会被误判成"还在跑"。两个方向都是静默的错报，而这道门禁的全部价值就是
//! 它拦得对：错报一次就会有人学会绕过它。
//!
//! **兜底（本文件里唯一的时间上限）**：[`MAX_LIVE_AGE_MS`]——持有锁超过这个时长仍没结束的
//! 记录不再算"活"。它不是判活手段（判活靠锁），是防一把**被卡死进程长期占着**的锁把这个
//! 工作目录**永久锁死**。取 7 天：生产最长的构建是 iOS 冷构建量级（37 分钟，
//! `docs/verification/14`），差了两个数量级；宁可长到几乎不可能误杀真实并发，也不短到漏报。
//!
//! **失败方向的选择**：锁探测本身出错（非 `WouldBlock` 的 IO 错误）时判**"不活"**——
//! 宁可漏拦一次（两个构建并行，退回今天的形态），也不凭空拦住一个本可以跑的构建
//! （后者会让用户学会绕过门禁，而一道被绕过的门禁等于不存在）。

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::pull::observation::unix_millis;

/// 注册表 schema 版本。读到别的版本不报错（字段都带 `#[serde(default)]`），写回时统一升到本版本。
const REGISTRY_VERSION: u32 = 1;

/// 一条"活"记录的最长存活时长——见模块头"判活"一节的取舍理由。
const MAX_LIVE_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// 已结束的记录最多保留多少条（按 `started_at_ms` 倒序）——注册表是给人看的信息，不是审计日志，
/// 无上限增长只会让它变成没人读的大文件。活着的记录**永远**不因此被裁掉。
const KEEP_FINISHED: usize = 20;

/// 已结束记录的最长保留时长——超过它、又不在 `KEEP_FINISHED` 之列的记录清掉。
const RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// 抢锁的重试上限：40 × 25ms ≈ 1s。**有界**——两把锁都是本地文件锁，正常持有时长是毫秒级；
/// 为了它们无限等待，等于把一个本地状态文件变成构建的阻塞点。超时一律降级成"说一声继续"
/// （注册表锁）或"判定为另一个 forge 正在提交"（提交窗口锁），两者都不挂起构建。
const LOCK_RETRY_ATTEMPTS: u32 = 40;
const LOCK_RETRY_SLEEP: Duration = Duration::from_millis(25);

/// 记录命令行时最多保留多少个参数——只为人能认出"那个终端在构建什么"，不做完整审计。
const MAX_COMMAND_ARGS: usize = 16;

fn registry_path(project_root: &Path) -> PathBuf {
    project_root.join(".forge").join("state").join("builds.json")
}

fn registry_lock_path(project_root: &Path) -> PathBuf {
    project_root.join(".forge").join("state").join("builds.lock")
}

/// **提交窗口锁**：`gate 读注册表 → register 写自己那条记录` 这一段必须互斥（见模块头
/// 设计点 2）。与注册表锁分开，是因为它要跨一次网络提交（`POST /v1/builds`）持有，
/// 而注册表锁只该在读写 `builds.json` 的瞬间持有——混用会把"读写一个小 json"变成
/// "阻塞一整个网络往返"。
fn submission_window_lock_path(project_root: &Path) -> PathBuf {
    project_root.join(".forge").join("state").join("builds.gate.lock")
}

fn liveness_lock_path(project_root: &Path, job_id: &str) -> PathBuf {
    project_root.join(".forge").join("state").join("builds").join(format!("{job_id}.lock"))
}

/// 一条构建记录。字段全部 `#[serde(default)]` 兼容旧文件——将来加字段时，旧文件必须仍能读出来
/// （`hooks/journal.rs` 的 `frozen_spec` 就是这么做的，§67：不发明第二种形态）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BuildRecord {
    pub job_id: String,
    /// 发起这次构建的进程 pid——**只用于展示**（让人认出那个终端），不参与判活（见模块头）。
    pub pid: u32,
    /// 发起时的命令行（截断到 [`MAX_COMMAND_ARGS`] 个参数）。
    #[serde(default)]
    pub command: Vec<String>,
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    /// 这次构建落在哪台 runner 上——提交那一刻还不知道（要等 manager 分配），由
    /// [`BuildGuard::note_runner`] 在 `runner_allocated` 事件到达时补写。
    #[serde(default)]
    pub runner_id: Option<String>,
    #[serde(default)]
    pub runner_name: Option<String>,
}

/// 对外展示的"还活着的另一个构建"——从 [`BuildRecord`] 摘出来的只读视图，避免调用方
/// 依赖内部字段集（将来加字段不会破坏调用方）。
#[derive(Debug, Clone, PartialEq)]
pub struct LiveBuild {
    pub job_id: String,
    pub pid: u32,
    pub started_at_ms: u64,
    pub command: Vec<String>,
    pub runner_name: Option<String>,
}

impl LiveBuild {
    /// 已经跑了多久（`now_ms` 由调用方给，方便测试注入时间）。
    pub fn elapsed_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.started_at_ms)
    }

    /// 一行可读的命令——用空格拼、过长截断（`command_line` 是展示用，不保证可被 shell 复原）。
    pub fn command_line(&self) -> String {
        const MAX_CHARS: usize = 120;
        let joined = self.command.join(" ");
        if joined.chars().count() <= MAX_CHARS {
            return joined;
        }
        let mut out: String = joined.chars().take(MAX_CHARS).collect();
        out.push('…');
        out
    }
}

/// 注册表全文。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct BuildRegistry {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub builds: Vec<BuildRecord>,
}

impl BuildRegistry {
    /// 文件不存在 → 空注册表（`Ok`，不是错误：从没在本机构建过是完全正常的状态）。
    /// **内容解析不了 → `InvalidData`**（调用方据此决定"响一声并从空表重建"，见
    /// [`with_registry_locked`]）——不静默当成空表，那会让一份损坏的注册表永远没人知道。
    pub fn load(project_root: &Path) -> io::Result<BuildRegistry> {
        let path = registry_path(project_root);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let mut registry: BuildRegistry = serde_json::from_str(&text).map_err(|err| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("解析 {} 失败: {err}", path.display()))
                })?;
                if registry.version == 0 {
                    registry.version = REGISTRY_VERSION;
                }
                Ok(registry)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BuildRegistry { version: REGISTRY_VERSION, builds: Vec::new() }),
            Err(err) => Err(err),
        }
    }

    /// 原子写：先写同目录临时文件再 `rename`——跟 `hooks::journal::Journal::save` 同款手法
    /// （§67：不发明第二种）。
    ///
    /// 🔴 **这里用固定临时路径（`{path}.json.tmp`）而不是 `crate::fs_atomic::write`，是有意的**，
    /// 理由与 `journal::Journal::save` 的文档逐字同源：**本函数的全部生产调用点都先经过
    /// [`with_registry_locked`] 拿到注册表 flock 才会调用它** ⇒ 同一时刻永远只有一个进程在写
    /// `builds.json`，固定临时路径不会被第二个写者踩，`fs_atomic` 要解决的"多写者撞同一个
    /// tmp"问题在这里根本不会发生。
    ///
    /// ⚠️ **判据（新增调用路径时必须过一遍）**：**先确认自己也持有注册表锁**，不能只看
    /// "这个工程应该没别人在写"就跳过加锁。固定 tmp + 无锁并发正是 `state.rs` 那条孤儿 job
    /// 缺陷的成因（qa 2026-09-09 实测共享 HOME 下 1/3 概率 `ENOENT`，**而那时 job 已经提交
    /// 了**）——那处的修法是把 tmp 名改成每写者唯一（`fs_atomic`），本函数没走那条路，靠的是
    /// 锁。
    pub fn save(&self, project_root: &Path) -> io::Result<()> {
        let path = registry_path(project_root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).expect("BuildRegistry 的字段都是标准可派生类型，序列化不应失败");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// 当前还活着的构建（按 `started_at_ms` 升序——先来的排前面，读起来就是"谁先在这儿的"）。
    pub fn live_builds(&self, project_root: &Path, now_ms: u64) -> Vec<LiveBuild> {
        let mut live: Vec<LiveBuild> = self
            .builds
            .iter()
            .filter(|rec| record_is_live(project_root, rec, now_ms))
            .map(|rec| LiveBuild {
                job_id: rec.job_id.clone(),
                pid: rec.pid,
                started_at_ms: rec.started_at_ms,
                command: rec.command.clone(),
                runner_name: rec.runner_name.clone(),
            })
            .collect();
        live.sort_by_key(|b| b.started_at_ms);
        live
    }

    /// 裁掉不需要继续留着的记录：活着的**永远**保留；已结束的按 `started_at_ms` 倒序保留
    /// [`KEEP_FINISHED`] 条、且不超过 [`RETENTION_MS`]。
    fn prune(&mut self, project_root: &Path, now_ms: u64) -> usize {
        let mut live: Vec<BuildRecord> = Vec::new();
        let mut finished: Vec<BuildRecord> = Vec::new();
        for rec in self.builds.drain(..) {
            if record_is_live(project_root, &rec, now_ms) {
                live.push(rec);
            } else {
                finished.push(rec);
            }
        }
        finished.sort_by_key(|r| std::cmp::Reverse(r.started_at_ms));
        let before = finished.len();
        finished.retain(|rec| now_ms.saturating_sub(rec.started_at_ms) <= RETENTION_MS);
        finished.truncate(KEEP_FINISHED);
        let dropped = before.saturating_sub(finished.len());
        self.builds = live;
        self.builds.extend(finished);
        dropped
    }

    fn upsert(&mut self, record: BuildRecord) {
        if let Some(existing) = self.builds.iter_mut().find(|r| r.job_id == record.job_id) {
            *existing = record;
        } else {
            self.builds.push(record);
        }
    }
}

/// 判活：三个条件**全部**成立才算活着。顺序上先做便宜的判断（时间戳），最后才碰文件系统。
fn record_is_live(project_root: &Path, rec: &BuildRecord, now_ms: u64) -> bool {
    if rec.finished_at_ms.is_some() {
        return false;
    }
    if now_ms.saturating_sub(rec.started_at_ms) > MAX_LIVE_AGE_MS {
        return false;
    }
    liveness_lock_is_held(project_root, &rec.job_id)
}

/// 探测一把锁是否**被别的打开描述持有**。`None` = 探测不了（锁文件打不开，或 `try_write`
/// 报了个非 `WouldBlock` 的错误）。
///
/// **为什么不替调用方选一个默认值**：两个调用方对"探测不了"的处置**方向相反**，而且各自
/// 都有明确理由——
/// - [`liveness_lock_is_held`]（判活）：探测不了 ⇒ 判**"不活"**（宁可漏拦一次，也不凭空
///   拦住一个本可以跑的构建）；
/// - [`register_inner`] 的窗口自检：探测不了 ⇒ 判**"窗口非空"**（宁可漏报一次，也绝不误炸
///   一条正常构建）。
///
/// 把这个选择留在调用方，是为了让"方向"这件事在各自的使用点被看见，而不是藏在共用函数里。
///
/// ⚠️ 探测本身会**短暂持有**锁（`Ok` 分支拿到 guard 后立刻随 arm 结束释放）——两个调用方
/// 都只在"锁此刻应该有人持有 / 没人持有"的语义下用它，没有别的副作用。
fn lock_is_held_at(path: &Path) -> Option<bool> {
    // 不 `create`：锁文件不存在 ⇒ 那个构建从没在本机注册过（或记录早于本功能），
    // 顺手也不在别人的目录里留垃圾。
    let file = std::fs::OpenOptions::new().read(true).write(true).open(path).ok()?;
    let lock: &'static mut fd_lock::RwLock<std::fs::File> = Box::leak(Box::new(fd_lock::RwLock::new(file)));
    match lock.try_write() {
        // 我们拿到了 ⇒ 没别人持有。
        Ok(_guard) => Some(false),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Some(true),
        // 其它 IO 错误：探测不了，交给调用方决定方向。
        Err(_) => None,
    }
}

/// 另一个进程是否仍持有这个 job 的"我还在跑"锁。**这就是 pid 复用问题消失的地方**：
/// 锁属于打开的文件描述，不属于 pid；进程无论怎么死，内核都会释放它。
///
/// 探测不了时判**"不活"**——宁可少报，不凭空报（见模块头"失败方向的选择"）。
fn liveness_lock_is_held(project_root: &Path, job_id: &str) -> bool {
    lock_is_held_at(&liveness_lock_path(project_root, job_id)).unwrap_or(false)
}

/// 提交窗口此刻是否**空着**（没人持有）。**探测不了时判"没空"**（见 [`lock_is_held_at`]）
/// ——这个方向是给下面那条 `debug_assert` 用的：只读挂载 / `.forge/state` 被文件占位 /
/// NFS 无 flock 这些**本来就 fail-open 放行**的场景，探测不了 ⇒ 不能把一条正常构建炸掉。
fn submission_window_is_free(project_root: &Path) -> bool {
    matches!(lock_is_held_at(&submission_window_lock_path(project_root)), Some(false))
}

/// 独占一把锁的凭证——`Drop` 时释放（跟 `hooks::journal::JobLock` 同一形态、同一理由：
/// 持锁期间调用方可能因为 `?` 提前返回，让 RAII 负责释放比要求每条错误路径都记得解锁可靠）。
struct JobLock {
    _guard: fd_lock::RwLockWriteGuard<'static, std::fs::File>,
}

/// 抢一把锁——**有界重试**，超时返回 `WouldBlock` 而不是无限等（见 [`LOCK_RETRY_ATTEMPTS`]）。
/// 注册表锁与提交窗口锁共用这一份（§67：同一个动作只有一种形态），只有锁文件路径不同。
fn acquire_lock_at(path: &Path) -> io::Result<JobLock> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(path)?;
    for attempt in 0..LOCK_RETRY_ATTEMPTS {
        // ⚠️ `Box::leak` 在循环**里面**：`fd_lock` 的 `try_write` 返回的 guard 借的是这把
        // `RwLock` 本身，而我们要把它带出函数（`'static`）——同一把锁没法在一次借用还活着
        // 的时候再借第二次（第一次借用已经是 `'static`）。每轮泄漏一个极小的 `RwLock`，
        // 上限 `LOCK_RETRY_ATTEMPTS` 个，且只在真的撞锁时才发生。
        //
        // ⚠️ **与 `journal::try_lock_job` 的已知差异**（reviewer 指出，**本批有意不改**）：
        // 那个函数不重试，整次调用只泄漏一个 `RwLock`；这里有界重试，最坏泄漏 40 个。每次
        // 泄漏的是几十字节、且只在真的撞锁时发生——为它引入"把 `RwLock` 放进 `JobLock`
        // 自持"之类的结构，会让 `JobLock` 从"借一个 `'static`"变成需要装箱自持，改动面远
        // 大于收益。记在这里，不让它成为一个"没人知道"的差异。
        let lock: &'static mut fd_lock::RwLock<std::fs::File> = Box::leak(Box::new(fd_lock::RwLock::new(file.try_clone()?)));
        match lock.try_write() {
            Ok(guard) => return Ok(JobLock { _guard: guard }),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if attempt + 1 < LOCK_RETRY_ATTEMPTS {
                    std::thread::sleep(LOCK_RETRY_SLEEP);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        format!("等待锁超时（约 {}ms）：{}", LOCK_RETRY_ATTEMPTS as u64 * LOCK_RETRY_SLEEP.as_millis() as u64, path.display()),
    ))
}

/// 抢注册表锁——见 [`acquire_lock_at`]。
fn acquire_registry_lock(project_root: &Path) -> io::Result<JobLock> {
    acquire_lock_at(&registry_lock_path(project_root))
}

/// 持锁读改写注册表。**所有**对 `builds.json` 的写入都必须经过这里——这是并发安全的唯一入口。
///
/// 内容损坏时：把原文件**改名留档**（不删，证据还在）、从空表重建，并把这件事写进 `warnings`
/// 让调用方响一声。选"留档重建"而不是"报错不动"，是因为后者会让一条损坏的注册表让**每一条**
/// 后续命令都报同样的错——那是噪音，用户会开始忽略它，等于没有提示。
fn with_registry_locked<T>(
    project_root: &Path,
    f: impl FnOnce(&mut BuildRegistry, &mut Vec<String>) -> T,
) -> io::Result<(T, Vec<String>)> {
    let _lock = acquire_registry_lock(project_root)?;
    let mut warnings: Vec<String> = Vec::new();
    let mut registry = match BuildRegistry::load(project_root) {
        Ok(registry) => registry,
        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
            let quarantine = quarantine_corrupt_registry(project_root)?;
            warnings.push(format!("并发构建注册表无法解析（{err}），已留档为 {} 并从空表重建", quarantine.display()));
            BuildRegistry { version: REGISTRY_VERSION, builds: Vec::new() }
        }
        Err(err) => return Err(err),
    };
    let value = f(&mut registry, &mut warnings);
    registry.version = REGISTRY_VERSION;
    registry.save(project_root)?;
    Ok((value, warnings))
}

/// 把解析不了的 `builds.json` 改名成 `builds.json.corrupt-<毫秒>`。返回留档路径。
fn quarantine_corrupt_registry(project_root: &Path) -> io::Result<PathBuf> {
    let path = registry_path(project_root);
    let quarantine = path.with_extension(format!("json.corrupt-{}", unix_millis()));
    std::fs::rename(&path, &quarantine)?;
    Ok(quarantine)
}

/// [`register`] 的产物：这次构建自己的持锁凭证 + 非致命问题。
pub struct Registration {
    /// 非致命问题（注册表损坏被留档、锁超时被降级……）。调用方应逐条打到 stderr——
    /// 但**不得**据此改变构建的退出码或阻断构建。
    pub warnings: Vec<String>,
    /// 持有它就代表"这次构建在本机活着"；`Drop` 时自动落 `finished_at_ms`。
    pub guard: BuildGuard,
}

/// 真正写注册表这一步——**私有**：唯一的公开入口是 [`Gate::register`]，它把"写记录"与
/// "释放提交窗口"绑成一个不可分割的动作（理由见该方法的文档）。
///
/// **顺序是有意的**：先拿到自己那把活锁，再进注册表读改写。反过来的话，别的进程会在一小段
/// 窗口里看见一条"没有锁、也没结束"的记录——按 [`record_is_live`] 那是"不活"，等于刚注册
/// 就漏报。
fn register_inner(project_root: &Path, job_id: &str, command: Vec<String>) -> io::Result<Registration> {
    // 🔴 **W5 守卫**（reviewer 2026-09-09 实测：把 `drop(hold)` 提到本函数**之前**，接线测试
    // + qa 的 6 条进程级 e2e **全绿**——这是新形态下唯一没有任何用例能抓到的回归，等于把
    // W3 那条竞态搬进了 `Gate::register` 内部）。按 §㊽ 的判据：doc 里声明了它也挡不住
    // "完全不知道那段 doc 的人"，所以要让它**会响**。
    //
    // 机制与 `liveness_lock_is_held` 同源（那边有现成用例钉着"同进程第二个 fd 拿不到同一把
    // flock"）：在本函数入口用**另一个 fd** 再拿一次提交窗口锁——
    // - 拿不到（`WouldBlock`）⇒ 窗口仍被 `Gate::register` 手里那份持有 ⇒ 正常；
    // - 拿得到 ⇒ 窗口**已经空了** ⇒ `drop(hold)` 被提前了 ⇒ 断言失败。
    //
    // `debug_assert`：release 零开销；探测不了时 `submission_window_is_free` 判"没空"，
    // 所以 fail-open 那几条路径（锁文件根本建不出来）不会误炸。
    debug_assert!(
        !submission_window_is_free(project_root),
        "提交窗口在 register_inner 入口就已经是空的——说明 Gate::register 把 drop(hold) 提到了写记录之前（见 Gate 的类型文档）"
    );
    let guard = BuildGuard::acquire(project_root, job_id)?;
    let now_ms = unix_millis();
    let mut command = command;
    command.truncate(MAX_COMMAND_ARGS);
    let record = BuildRecord {
        job_id: job_id.to_string(),
        pid: std::process::id(),
        command,
        started_at_ms: now_ms,
        finished_at_ms: None,
        runner_id: None,
        runner_name: None,
    };
    let (dropped, warnings) = with_registry_locked(project_root, |registry, _warnings| {
        let dropped = registry.prune(project_root, now_ms);
        registry.upsert(record);
        dropped
    })?;
    if dropped > 0 {
        tracing::debug!(dropped, "并发构建注册表：裁掉了过期的历史记录");
    }
    Ok(Registration { warnings, guard })
}

/// 这次构建在本机的"我还活着"凭证。持有期间：这把 job 专属的 flock 被本进程独占，
/// 别的进程据此判定"这个 job 还在跑"。
pub struct BuildGuard {
    project_root: PathBuf,
    job_id: String,
    finished: std::cell::Cell<bool>,
    /// **故意留到最后**：字段按声明顺序 drop，`_lock` 最后释放——先落 `finished_at_ms`
    /// 再放开锁，别的进程不会看到"锁没了但还没结束"的中间态。
    _lock: JobLock,
}

impl BuildGuard {
    fn acquire(project_root: &Path, job_id: &str) -> io::Result<BuildGuard> {
        let path = liveness_lock_path(project_root, job_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
        let lock: &'static mut fd_lock::RwLock<std::fs::File> = Box::leak(Box::new(fd_lock::RwLock::new(file)));
        // 自己这个 job 的活锁必须是独占的：拿不到说明**同一个 job** 已经有一个进程在跑
        // （理论上不该发生——job_id 由 manager 分配且唯一——真发生了也不能覆盖它的凭证）。
        match lock.try_write() {
            Ok(guard) => Ok(BuildGuard { project_root: project_root.to_path_buf(), job_id: job_id.to_string(), finished: std::cell::Cell::new(false), _lock: JobLock { _guard: guard } }),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("本机已有一个进程在为 {job_id} 登记活锁"))),
            Err(err) => Err(err),
        }
    }

    pub fn job_id(&self) -> &str {
        &self.job_id
    }

    /// manager 分配完 runner 之后补写——让提示里能直接说"那一台是 runner-linux-3"，
    /// 而不是只讲机制。失败只 debug，不影响构建。
    pub fn note_runner(&self, runner_id: &str, runner_name: &str) {
        let result = with_registry_locked(&self.project_root, |registry, _warnings| {
            if let Some(record) = registry.builds.iter_mut().find(|r| r.job_id == self.job_id) {
                record.runner_id = Some(runner_id.to_string());
                record.runner_name = Some(runner_name.to_string());
            }
        });
        if let Err(err) = result {
            tracing::debug!(job_id = %self.job_id, error = %err, "并发构建注册表：记录 runner 归属失败（不影响构建）");
        }
    }

    /// 显式收尾（`Drop` 也会做，且幂等）。返回是否真的写进去了。
    pub fn finish(&self) -> bool {
        if self.finished.replace(true) {
            return true;
        }
        let now_ms = unix_millis();
        let result = with_registry_locked(&self.project_root, |registry, _warnings| {
            if let Some(record) = registry.builds.iter_mut().find(|r| r.job_id == self.job_id) {
                record.finished_at_ms = Some(now_ms);
            }
        });
        match result {
            Ok(_) => true,
            Err(err) => {
                // 绝不 `let _ = ...` 静默吞掉（`cli/output.rs:74`/`:89` 的教科书现场）。
                eprintln!("⚠ 并发构建注册表：标记构建 {} 结束失败（不影响构建结果）: {err}", self.job_id);
                false
            }
        }
    }
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        // `finish` 已经显式做过就不再重复写一次文件。
        if self.finished.get() {
            return;
        }
        let _ = self.finish();
    }
}

/// 门禁判定结果。
#[derive(Debug, Clone, PartialEq)]
pub enum GateDecision {
    /// 本目录没有其它活跃构建（或注册表不可用时的 fail-open）——照常提交。
    Allow,
    /// 本目录还有活跃构建——**拦住，不提交**。
    Blocked { live: Vec<LiveBuild> },
    /// 抢不到提交窗口锁：**另一个 forge 进程占着本目录的提交窗口**（见模块头设计点 2）。
    /// ⚠️ 只说"占着"，**不说"正在提交"**——窗口正常只覆盖毫秒级，但持有者也可能卡住，
    /// 而"正在提交"这句话在打印出来的时候可能已经不成立（qa 实测过 2.0s 的持有）。
    BlockedSubmitting,
}

/// 一次门禁检查的结果。**持有 `hold` 期间提交窗口是独占的**，而窗口的释放与
/// [`Gate::register`] 是同一个不可分割的动作（见该方法文档）——没有单独的 `close()`
/// 可调，也不该有：那正是 W3 那条 mutation 想制造的缝隙。
///
/// ⚠️ **已知盲区（本批有意接受的最弱环）**：模块外**拿不到也丢不掉** `hold`——字段私有、
/// 无 getter、`Gate` 没有 `impl Drop`、`impl Gate` 只有 [`Gate::register`] 这一个方法
/// ⇒ **接线级**的"提前释放"在结构上不可能。但**模块内**改 `Gate::register` 的实现
/// （把 `drop(hold)` 提到 `register_inner(...)` 之前）仍能制造同一条缝隙，而**现有用例
/// 抓不到它**。它与 W4 那条同档（都靠"人不去改实现内部"），只是更难触发：W4 是挪一个
/// 调用点，这条是改一个刚被专门设计成不可分割的函数的内部。写在最显眼处，免得下一个人
/// 自己发现它。
pub struct Gate {
    hold: Option<JobLock>,
    pub decision: GateDecision,
    /// 非致命问题（注册表损坏被 fail-open 放行……）。调用方逐条打到 stderr，
    /// **不得**据此改变构建的退出码（除了 fail-open 本身就是"照常提交"）。
    pub warnings: Vec<String>,
}

impl Gate {
    /// 登记这次构建，**并在记录写成功之后立刻释放提交窗口**——窗口的生存期到此为止。
    ///
    /// 🔴 **为什么是"消费 `self` 的方法"，而不是"先 `close()` 再 `register()`"**：
    /// 语句顺序只能靠注释和 review 守，而"先打印链接、再登记"看起来**更自然**，下一个人
    /// 很可能挪回去。reviewer 2026-09-09 的两条 mutation 实测：
    /// - 把 `close_submission_window()` 从 register **之后**挪到**之前** ⇒ 接线用例仍全绿
    ///   （「读表→登记」不再互斥，正是模块头设计点 2 要防的 3 路并发提交）；
    /// - 把 close 挪到 `print_link_after_submit` **之后** ⇒ 接线用例 + qa 的 6 条进程级 e2e
    ///   **全绿**（观察点 `PUT /lease` 在链接之后，对"窗口是否已释放"不敏感）。
    ///
    /// ⇒ 按 §㊽ 的判据（假设做这件事的人**完全不知道**那条注释，他还会不会犯这个错？），
    /// 注释不产生红灯。把"释放窗口"和"登记"做成**同一个不可分割的动作**之后：
    /// - 先关窗口再登记 ⇒ **没有 `close()` 可调**（编译不过）；
    /// - 把登记挪到别的慢操作之后 ⇒ 窗口跟着一起被挪，接线用例（观察点 `PUT /lease`）
    ///   会因为"窗口还占着"而红。
    ///
    /// 释放点必须在**记录写成功之后**（`register_inner` 返回 `Ok` 才放），否则"读表→登记"
    /// 之间又会出现缝隙——那正是 W3 那条 mutation 想制造的。
    pub fn register(self, project_root: &Path, job_id: &str, command: Vec<String>) -> io::Result<Registration> {
        // 把窗口凭证从 `self` 里**取出来**，让它一直活到记录写成功之后：释放点因此紧贴
        // 在写记录之后一行，读代码的人不需要往上翻就能看到"窗口到哪儿为止"。
        let hold = self.hold;
        let registration = register_inner(project_root, job_id, command)?;
        // 记录已落盘 ⇒ 现在放窗口。失败路径（上面的 `?`）由 `hold` 在函数退出时释放，
        // 不存在"放早了"的形态。
        drop(hold);
        Ok(registration)
    }
}

/// 门禁检查：本目录还有别的活跃构建吗？
///
/// 顺序：**先抢提交窗口锁，再读注册表**——反过来的话，两个几乎同时启动的 `forge run`
/// 会双双读到"没有并发"然后双双提交，而"3 路并发提交"正是本任务要解决的现场。
pub fn evaluate_gate(project_root: &Path, replace_job_id: Option<&str>, now_ms: u64) -> Gate {
    let hold = match acquire_lock_at(&submission_window_lock_path(project_root)) {
        Ok(lock) => lock,
        // 只有"锁被别人持有"（`WouldBlock`，由 `acquire_lock_at` 的重试超时构造出来）才是
        // "另一个 forge 正在提交"——那正是要拦的情形本身，也是本文件里唯一不 fail-open 的分支。
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            return Gate {
                hold: None,
                decision: GateDecision::BlockedSubmitting,
                warnings: vec![format!("另一个 forge 进程正持有本目录的提交窗口锁: {err}")],
            };
        }
        // 🔴 其余 IO 错误**不是**"有人在提交"：只读挂载的工程目录、共享 checkout、磁盘满、
        // NFS 不支持 flock、`.forge/state` 被一个文件占位……这些都让**锁文件根本建不出来**。
        // 判据与模块头"失败方向的选择"、以及同文件 `liveness_lock_is_held` 的 Err 分支
        // **必须一致**（§67：同一个动作只有一种形态）：宁可漏拦一次，也不凭空拦住一个本可以
        // 跑的构建——后者会让**整个目录永远无法构建**，而 `BlockedSubmitting` 的文案里连
        // "换目录"这条逃生门都没有，还会让用户去找一个并不存在的卡死进程。
        Err(err) => {
            return Gate {
                hold: None,
                decision: GateDecision::Allow,
                warnings: vec![format!(
                    "并发构建门禁不可用（提交窗口锁建不出来: {err}），本次不检查并发就提交"
                )],
            };
        }
    };
    let live = match BuildRegistry::load(project_root) {
        Ok(registry) => registry.live_builds(project_root, now_ms),
        Err(err) => {
            // fail-open（模块头设计点 1）：损坏的状态文件不该让人完全无法构建。
            return Gate {
                hold: Some(hold),
                decision: GateDecision::Allow,
                warnings: vec![format!("并发构建门禁不可用，本次不检查并发就提交（注册表读取失败: {err}）")],
            };
        }
    };
    // `--replace` 要取消的那个 job 不算"别人"——否则唯一的逃生门会被自己的门禁挡住：
    // 用户按提示敲 `forge --replace run …`，替换目标那一刻还活着，门禁又会拦一次。
    let live: Vec<LiveBuild> = live
        .into_iter()
        .filter(|build| Some(build.job_id.as_str()) != replace_job_id)
        .collect();
    let decision = if live.is_empty() { GateDecision::Allow } else { GateDecision::Blocked { live } };
    Gate { hold: Some(hold), decision, warnings: Vec::new() }
}

/// 门禁给出的出路——**数据驱动**（本仓库 custom 规则：新增一条出路只加一行表项，
/// 组装流程一个字不用动）。`{job}` 会被替换成具体 job id。
///
/// 🔴 **顺序是判据，不是排版**（qa 2026-09-09 用真实进程实测）：`--replace` 一次只取消
/// **最近提交的那一个**，所以只有一个活跃构建时它才能一步到位。⇒ 两张表按活跃数分流，
/// 且**第一条必须让用户照着敲就能推进**。
const GATE_EXITS_SINGLE: &[(&str, &str)] = &[
    ("取消它并开始这次", "forge --replace run <你的命令>"),
    ("只取消、不提交", "forge cancel {job}"),
    ("等它跑完再看结果", "forge attach {job}"),
    ("确实要并行", "换一个工作目录 / worktree（不同目录 = 不同 workspace_tag，互不影响）"),
];

/// 多个活跃构建时的出路。**第一条必须是"逐个取消"**——qa 实测：存量 3 个活跃时用户照
/// 原来的第一条（`--replace`）敲，只会再被拦一次（`--replace` 一次只清掉最近那一个），
/// 得读到第二条才走对路。判据：**从上往下照第一条敲，必须能推进**。
const GATE_EXITS_MULTIPLE: &[(&str, &str)] = &[
    ("然后原样重跑本命令", "<你的命令>"),
    ("等某一个跑完再看结果", "forge attach {job}"),
    ("确实要并行", "换一个工作目录 / worktree（不同目录 = 不同 workspace_tag，互不影响）"),
];

/// 拦住时必须说清"为什么"——用户不知道后果就不会去选那三条出路。
const GATE_REASON: &str = "同一目录不并发构建——两次构建的产物会拉回同一个本地路径互相覆盖（本地直接跑 gradle 也一样）";

/// 组装门禁要打的那几行。`Allow` 返回空 `Vec`——**这是噪音纪律的落点**：没有并发就
/// 一个字都不打印，行为与今天逐字节一致。
pub fn gate_message(decision: &GateDecision, now_ms: u64) -> Vec<String> {
    match decision {
        GateDecision::Allow => Vec::new(),
        // ⚠️ **不断言"正在提交"**（qa 实测：提交完成后窗口仍被持有 2.0s，那 2 秒里这条文案
        // 说的是一件不成立的事）。只陈述**可核实的事实**——"那个锁被另一个进程占着"——
        // 并给出下一步与逃生门（`Blocked` 有"换目录"，这里以前没有）。
        GateDecision::BlockedSubmitting => vec![
            "✕ 本目录的「提交窗口」被另一个 forge 进程占着，本次没有提交（避免同目录并发）".to_string(),
            "  窗口只覆盖「检查→提交→登记」，正常是毫秒级；持续几秒以上说明那个进程卡住了。".to_string(),
            "  等几秒原样重试即可；一直如此就换一个工作目录 / worktree（不同目录 = 不同 workspace_tag，互不影响）".to_string(),
        ],
        GateDecision::Blocked { live } => {
            let mut lines = vec![format!("✕ 本目录已有 {} 个构建在进行，本次没有提交：", live.len())];
            for build in live {
                let elapsed = crate::format::format_duration(Duration::from_millis(build.elapsed_ms(now_ms)));
                let runner = match &build.runner_name {
                    Some(name) => format!(" · {name}"),
                    None => String::new(),
                };
                lines.push(format!(
                    "    · {}（已跑 {elapsed} · pid {}{runner}）：{}",
                    build.job_id,
                    build.pid,
                    build.command_line()
                ));
            }
            lines.push(format!("  {GATE_REASON}"));
            // `live` 理论上非空（`GateDecision::Blocked` 只在 live 非空时构造），但这个类型是
            // `pub`、字段也是 `pub`——外部可以直接拼一个空 `Blocked` 出来，`live[0]` 会 panic。
            // 用 `first()` + 占位符兜住：展示用的一行不值得让整个命令崩。
            let sample_job = live.first().map(|build| build.job_id.as_str()).unwrap_or("<job_id>");
            lines.push("  选一个：".to_string());
            if live.len() > 1 {
                // 第一条 = 逐个取消（见 `GATE_EXITS_MULTIPLE` 的文档）。
                lines.push(format!(
                    "    先逐个取消（本目录有 {} 个活跃构建，一次只能取消一个；直接 --replace 只会取消最近那一个，会被再拦一次）：",
                    live.len()
                ));
                for build in live {
                    lines.push(format!("      forge cancel {}", build.job_id));
                }
                for (label, template) in GATE_EXITS_MULTIPLE {
                    lines.push(format!("    {label}  {}", template.replace("{job}", sample_job)));
                }
                lines.push("  （只剩 1 个活跃构建时，`forge --replace run <你的命令>` 可以一步取消+提交）".to_string());
            } else {
                for (label, template) in GATE_EXITS_SINGLE {
                    lines.push(format!("    {label}  {}", template.replace("{job}", sample_job)));
                }
            }
            // 取消 ≠ 立刻可提交：对方那个 `forge run` 进程要先观察到取消、自己退出，它的活锁
            // 才会释放。不写这一句，用户会以为"取消了但还是被拦"是坏了。
            lines.push("  （取消后对方进程要几秒才退出，稍等再原样重试即可）".to_string());
            lines
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project_root(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-build-registry-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cmd(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// 测试用：走**生产同一条路径**（`evaluate_gate` 取窗口 → `Gate::register` 登记并释放
    /// 窗口）。**不直接调私有的 `register_inner`**——否则测的是一个调用方根本写不出来的形状，
    /// 而"登记与释放窗口不可分割"这条性质正是要靠"调用方只能这么写"来守的。
    fn register_via_gate(root: &Path, job_id: &str, command: Vec<String>) -> Registration {
        evaluate_gate(root, None, unix_millis())
            .register(root, job_id, command)
            .expect("测试前提：门禁应放行且登记成功")
    }

    // ── 基本读写 ───────────────────────────────────────────────────────────────

    #[test]
    fn load_不存在的注册表返回空表_不是错误() {
        let root = temp_project_root("load-missing");
        let registry = BuildRegistry::load(&root).unwrap();
        assert_eq!(registry.builds, Vec::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save再load往返不丢字段() {
        let root = temp_project_root("round-trip");
        let mut registry = BuildRegistry { version: REGISTRY_VERSION, builds: Vec::new() };
        registry.upsert(BuildRecord {
            job_id: "job_a".into(),
            pid: 4242,
            command: cmd(&["forge", "run", ":app:assembleDebug"]),
            started_at_ms: 1000,
            finished_at_ms: Some(2000),
            runner_id: Some("run_x".into()),
            runner_name: Some("runner-linux-3".into()),
        });
        registry.save(&root).unwrap();

        let back = BuildRegistry::load(&root).unwrap();
        assert_eq!(back, registry);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧文件（没有 `runnerId` 等新字段）必须仍能读出来——加字段不许让旧文件变成
    /// 解析错误。手写 JSON，不通过当前代码生成（用当前代码生成再删字段，测的是"我以为旧文件
    /// 长什么样"，不是旧文件本身）。
    #[test]
    fn load_旧注册表文件缺少可选字段时仍能读出() {
        let root = temp_project_root("load-legacy");
        let path = root.join(".forge").join("state");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("builds.json"),
            r#"{"version":1,"builds":[{"jobId":"job_old","pid":7,"startedAtMs":123}]}"#,
        )
        .unwrap();

        let registry = BuildRegistry::load(&root).unwrap();
        assert_eq!(registry.builds.len(), 1);
        assert_eq!(registry.builds[0].job_id, "job_old");
        assert_eq!(registry.builds[0].command, Vec::<String>::new());
        assert_eq!(registry.builds[0].finished_at_ms, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── 判活 ──────────────────────────────────────────────────────────────────

    /// 反证「pid 判活」：记录里的 pid **就是当前测试进程自己的 pid**（必然存活），但它没有
    /// 持有活锁 ⇒ 必须判"不活"。更笨的实现（`kill(pid, 0)` 或 `/proc/<pid>` 存活判断）会
    /// 把这条记录判成活的，凭空报出一个不存在的并发。
    #[test]
    fn 判活_只有pid存活但没人持有活锁时不算活_防pid复用误报() {
        let root = temp_project_root("pid-reuse");
        let now = unix_millis();
        let registry = BuildRegistry {
            version: REGISTRY_VERSION,
            builds: vec![BuildRecord {
                job_id: "job_dead".into(),
                // 当前进程的 pid——它绝对"活着"。
                pid: std::process::id(),
                command: cmd(&["forge", "run"]),
                started_at_ms: now - 1000,
                finished_at_ms: None,
                runner_id: None,
                runner_name: None,
            }],
        };
        assert!(
            registry.live_builds(&root, now).is_empty(),
            "记录里的 pid 存活但没有活锁，必须判为不活——否则 pid 复用会把别人的进程当成我们的构建"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 持有活锁 ⇒ 算活；`finished_at_ms` 已写 ⇒ 立刻不算活（哪怕锁还没释放）。
    #[test]
    fn 判活_持有活锁才算活_写入了结束时刻就不再算() {
        let root = temp_project_root("live-lock");
        let guard = BuildGuard::acquire(&root, "job_live").unwrap();
        let now = unix_millis();
        let mut registry = BuildRegistry {
            version: REGISTRY_VERSION,
            builds: vec![BuildRecord {
                job_id: "job_live".into(),
                pid: 1,
                command: cmd(&["forge", "run"]),
                started_at_ms: now,
                finished_at_ms: None,
                runner_id: None,
                runner_name: None,
            }],
        };
        assert_eq!(registry.live_builds(&root, now).len(), 1, "持锁的未结束记录必须算活");

        registry.builds[0].finished_at_ms = Some(now);
        assert!(registry.live_builds(&root, now).is_empty(), "写了结束时刻的记录不该再算活，哪怕活锁还在手上");

        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 时间上限兜底：一把被卡死进程长期占着的锁，超过 `MAX_LIVE_AGE_MS` 之后不再算活。
    #[test]
    fn 判活_超过最长存活时长后不再算活_防卡死进程把工作目录永久锁死() {
        let root = temp_project_root("max-age");
        let _guard = BuildGuard::acquire(&root, "job_stuck").unwrap();
        let now = unix_millis();
        let registry = BuildRegistry {
            version: REGISTRY_VERSION,
            builds: vec![BuildRecord {
                job_id: "job_stuck".into(),
                pid: 1,
                command: cmd(&["forge", "run"]),
                started_at_ms: now.saturating_sub(MAX_LIVE_AGE_MS + 1),
                finished_at_ms: None,
                runner_id: None,
                runner_name: None,
            }],
        };
        assert!(registry.live_builds(&root, now).is_empty(), "超过 MAX_LIVE_AGE_MS 的记录必须判为不活（锁还在也一样）");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── 并发写 ────────────────────────────────────────────────────────────────

    /// 8 个线程同时注册 8 个不同的 job，**一条记录都不能丢**。反证：把 `with_registry_locked`
    /// 里的 flock 去掉（或改成"读-改-写"不加锁），后写的线程会用自己读到的旧快照覆盖先写的，
    /// 最终记录数 < 8。
    #[test]
    fn 并发注册8个job_一条记录都不丢() {
        let root = temp_project_root("concurrent-write");
        let mut handles = Vec::new();
        for index in 0..8 {
            let root = root.clone();
            handles.push(std::thread::spawn(move || {
                let job_id = format!("job_conc_{index}");
                let registration = register_via_gate(&root, &job_id, cmd(&["forge", "run", ":app:assembleDebug"]));
                // 持锁到 join 之后：保证 8 条记录在断言时都还是"活的"。
                std::thread::sleep(Duration::from_millis(30));
                registration.guard
            }));
        }
        let guards: Vec<BuildGuard> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let registry = BuildRegistry::load(&root).unwrap();
        let mut ids: Vec<&str> = registry.builds.iter().map(|r| r.job_id.as_str()).collect();
        ids.sort_unstable();
        let mut expected: Vec<String> = (0..8).map(|i| format!("job_conc_{i}")).collect();
        expected.sort_unstable();
        assert_eq!(
            ids,
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "并发注册后 8 条记录必须一条不少，实际拿到 {} 条",
            registry.builds.len()
        );

        drop(guards);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── 门禁 ──────────────────────────────────────────────────────────────────

    /// 🔴 **反向用例（§㊸）**：本目录没有活跃构建时，门禁必须放行、且**一个字都不打印**。
    /// 只验"并发时拦住了"是不够的——"永远拦住"这个最笨的实现同样能通过那一条，
    /// 而它会让所有人都构建不了。
    #[test]
    fn 门禁_本目录没有活跃构建时放行且不产生任何提示() {
        let root = temp_project_root("gate-allow");
        let gate = evaluate_gate(&root, None, unix_millis());
        assert_eq!(gate.decision, GateDecision::Allow);
        assert!(gate.warnings.is_empty(), "正常情况不该有警告: {:?}", gate.warnings);
        assert!(gate_message(&gate.decision, unix_millis()).is_empty(), "放行时不许打印任何东西（噪音纪律）");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 核心用例：A 在跑 ⇒ B 的门禁拦住，提示点名 A、给全三条出路。
    #[test]
    fn 门禁_有活跃构建时拦住并列出_job与出路() {
        let root = temp_project_root("gate-block");
        let running = register_via_gate(&root, "job_running", cmd(&["forge", "run", ":app:assembleDebug"]));

        let gate = evaluate_gate(&root, None, unix_millis());
        match &gate.decision {
            GateDecision::Blocked { live } => {
                assert_eq!(live.len(), 1);
                assert_eq!(live[0].job_id, "job_running");
                assert_eq!(live[0].pid, std::process::id());
            }
            other => panic!("有活跃构建时必须拦住，实际 {other:?}"),
        }
        let joined = gate_message(&gate.decision, unix_millis()).join("\n");
        assert!(joined.contains("job_running"), "必须点名是谁: {joined}");
        assert!(joined.contains("assembleDebug"), "要能认出对方在构建什么: {joined}");
        for (label, template) in GATE_EXITS_SINGLE {
            assert!(joined.contains(label), "提示里缺少出路 `{label}`: {joined}");
            let rendered = template.replace("{job}", "job_running");
            assert!(joined.contains(&rendered), "提示里缺少可照敲的命令 `{rendered}`: {joined}");
        }
        assert!(joined.contains("换一个工作目录"), "换目录是唯一的逃生门，必须在: {joined}");
        assert!(joined.contains("稍等再原样重试"), "要说明『取消之后要等对方进程退出』，否则用户以为门禁坏了: {joined}");
        drop(running);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 多个活跃构建 ⇒ **全部**列出 + 逐条取消命令。这正是"只认 `last_job_id` 会死循环"
    /// 那个边界的防线：`--replace` 只取消最近提交的那一个，其余必须能被逐个清掉。
    #[test]
    fn 门禁_多个活跃构建时全部列出并给出逐条取消命令() {
        let root = temp_project_root("gate-multi");
        let a = register_via_gate(&root, "job_a", cmd(&["forge", "run"]));
        let b = register_via_gate(&root, "job_b", cmd(&["forge", "run"]));
        let c = register_via_gate(&root, "job_c", cmd(&["forge", "run"]));

        let gate = evaluate_gate(&root, None, unix_millis());
        match &gate.decision {
            GateDecision::Blocked { live } => assert_eq!(live.len(), 3, "三个活跃 job 必须全部列出，实际 {live:?}"),
            other => panic!("必须拦住，实际 {other:?}"),
        }
        let lines = gate_message(&gate.decision, unix_millis());
        let joined = lines.join("\n");
        for id in ["job_a", "job_b", "job_c"] {
            assert!(joined.contains(&format!("forge cancel {id}")), "每个活跃 job 都要有可照敲的取消命令: {joined}");
        }
        assert!(
            joined.contains("直接 --replace 只会取消最近那一个"),
            "多活跃时要说明 --replace 的局限: {joined}"
        );
        // 🔴 **顺序判据**（qa 实测）：用户从上往下照第一条敲必须能推进——第一个可照敲的
        // 命令必须是 `forge cancel`，不能是 `forge --replace`（后者在多活跃时只会再被拦一次）。
        let first_cmd = lines
            .iter()
            .find(|line| line.trim_start().starts_with("forge "))
            .expect("必须至少给一条可照敲的命令");
        assert!(
            first_cmd.contains("forge cancel"),
            "从上往下第一个可照敲的命令必须是 forge cancel（多活跃时 --replace 只会再被拦一次），实际是: {first_cmd}"
        );
        let first_cancel = lines.iter().position(|line| line.contains("forge cancel ")).expect("必须给逐条取消命令");
        let first_replace = lines.iter().position(|line| line.contains("forge --replace ")).expect("必须给出 --replace 这条出路");
        assert!(
            first_cancel < first_replace,
            "逐条取消必须排在 --replace 之前；实际 cancel@{first_cancel} replace@{first_replace}: {joined}"
        );
        drop(a);
        drop(b);
        drop(c);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `--replace` 的目标不算"别人"——否则唯一那条"取消它并开始这次"的出路会被自己的
    /// 门禁挡住（替换目标在提交那一刻还活着）。
    #[test]
    fn 门禁_replace的目标被排除_所以_replace_能生效() {
        let root = temp_project_root("gate-replace");
        let running = register_via_gate(&root, "job_running", cmd(&["forge", "run"]));
        let gate = evaluate_gate(&root, Some("job_running"), unix_millis());
        assert_eq!(gate.decision, GateDecision::Allow, "--replace 要取消的那一个不该算并发，否则逃生门自己把自己关死");
        // 真实调用点（`cli/run.rs`）在登记时顺带放窗口（`Gate::register`）；这里不登记，
        // 所以直接 `drop` 掉 Gate 释放窗口——否则下一次 `evaluate_gate` 会被自己的窗口锁
        // 挡住、判成 BlockedSubmitting。
        drop(gate);

        // 反证：排除的**只该是那一个**——还有别的活跃构建时仍然必须拦住。
        let other = register_via_gate(&root, "job_other", cmd(&["forge", "run"]));
        let gate = evaluate_gate(&root, Some("job_running"), unix_millis());
        match &gate.decision {
            GateDecision::Blocked { live } => {
                assert_eq!(live.len(), 1);
                assert_eq!(live[0].job_id, "job_other", "被排除的只该是 replace 目标，不能顺手把别人也放过去");
            }
            other => panic!("还有别的活跃构建时必须拦住，实际 {other:?}"),
        }
        drop(running);
        drop(other);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// fail-open：注册表损坏 ⇒ 放行 + 一条可打印的警告。一个损坏的状态文件让人完全
    /// 无法构建，代价远大于偶尔漏拦。
    #[test]
    fn 门禁_注册表损坏时放行并响一声() {
        let root = temp_project_root("gate-corrupt");
        let dir = root.join(".forge").join("state");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("builds.json"), b"{ not json").unwrap();

        let gate = evaluate_gate(&root, None, unix_millis());
        assert_eq!(gate.decision, GateDecision::Allow, "注册表损坏时必须 fail-open，不能把人锁死");
        assert_eq!(gate.warnings.len(), 1, "fail-open 必须响一声: {:?}", gate.warnings);
        assert!(gate.warnings[0].contains("门禁不可用"), "警告要说清是门禁降级: {:?}", gate.warnings);
        assert!(gate_message(&gate.decision, unix_millis()).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 提交窗口被占 ⇒ `BlockedSubmitting`。这是本文件里**唯一不 fail-open** 的一处：
    /// 抢不到窗口锁不是状态文件坏了，而是**另一个 forge 正在提交**——那正是要拦的情形。
    #[test]
    fn 门禁_提交窗口被占用时拦住_窗口关掉后恢复放行() {
        let root = temp_project_root("gate-window");
        let first = evaluate_gate(&root, None, unix_millis());
        assert_eq!(first.decision, GateDecision::Allow);

        let second = evaluate_gate(&root, None, unix_millis());
        assert_eq!(second.decision, GateDecision::BlockedSubmitting, "第一个还没关窗口，第二个必须判为『正在提交』");
        assert!(!second.warnings.is_empty(), "也要响一声: {:?}", second.warnings);
        let lines = gate_message(&second.decision, unix_millis());
        assert!(
            lines.iter().any(|line| line.contains("提交窗口」被另一个 forge 进程占着")),
            "文案要陈述可核实的事实（锁被占着），不要断言『正在提交』——qa 实测提交完成后窗口仍可能被持有: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("换一个工作目录")),
            "这条文案以前没有逃生门，现在必须有一条: {lines:?}"
        );

        drop(first);
        let third = evaluate_gate(&root, None, unix_millis());
        assert_eq!(third.decision, GateDecision::Allow, "窗口关掉之后就该放行");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 **blocker 回归（2026-09-09 reviewer 用真实二进制实测）**：锁文件**建不出来**时
    /// （只读挂载的工程目录 / 共享 checkout / 磁盘满 / NFS 不支持 flock / `.forge/state`
    /// 被一个文件占位），`evaluate_gate` 曾经无差别判成 `BlockedSubmitting` ⇒ **该目录永远
    /// 无法构建**，而那个文案里连"换目录"这条逃生门都没有，还会让用户去找一个并不存在的
    /// 卡死进程。
    ///
    /// 判据与同文件 [`liveness_lock_is_held`] 的 `Err` 分支一致：**只有 `WouldBlock` 才是
    /// "有人在用这把锁"**，其余 IO 错误一律 fail-open。
    /// 反证：把 `evaluate_gate` 的 `Err` 分支改回无差别 `BlockedSubmitting`，这条必红。
    #[test]
    fn 门禁_锁文件建不出来时放行并响一声_不判成正在提交() {
        let root = temp_project_root("gate-lock-io-error");
        // 让 `.forge/state` 是一个**文件**而不是目录 ⇒ `create_dir_all` 返回
        // `AlreadyExists`（os error 17，非 `WouldBlock`），锁文件根本建不出来。
        let forge = root.join(".forge");
        std::fs::create_dir_all(&forge).unwrap();
        std::fs::write(forge.join("state"), b"placeholder: make .forge/state not a directory").unwrap();

        let gate = evaluate_gate(&root, None, unix_millis());
        assert_eq!(
            gate.decision,
            GateDecision::Allow,
            "锁建不出来（只读挂载/共享 checkout/磁盘满/NFS 无 flock）必须 fail-open——判成 BlockedSubmitting 会让这个目录永远无法构建"
        );
        assert_eq!(gate.warnings.len(), 1, "fail-open 必须响一声: {:?}", gate.warnings);
        assert!(
            !gate.warnings[0].contains("另一个 forge"),
            "文案不能说成『另一个 forge 正在提交』——那会让用户去找一个不存在的卡死进程: {:?}",
            gate.warnings
        );
        assert!(gate.warnings[0].contains("门禁不可用"), "要说清是门禁降级: {:?}", gate.warnings);
        assert!(gate_message(&gate.decision, unix_millis()).is_empty(), "放行时不该打印门禁文案");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// minor（reviewer 指出）：`GateDecision` 是 `pub`、字段也 `pub`——外部可以直接拼一个
    /// **空的** `Blocked` 出来（本模块内部永远不会构造它，`evaluate_gate` 只在 live 非空时
    /// 才给 `Blocked`）。展示用的一行不该让整个命令 panic。
    #[test]
    fn 门禁提示_空列表不panic且用占位符() {
        let lines = gate_message(&GateDecision::Blocked { live: Vec::new() }, unix_millis());
        assert!(!lines.is_empty(), "拦住时总该有话说");
        assert!(
            lines.iter().any(|line| line.contains("<job_id>")),
            "没有具体 job 时用占位符，而不是 panic 或打一个空字符串: {lines:?}"
        );
    }

    /// 门禁与"谁在跑"必须是同一份事实：A 结束后门禁就该放行——不能出现"注册表说没人了、
    /// 门禁还拦着"这种两套判据。
    #[test]
    fn 门禁_活跃构建结束后立刻放行() {
        let root = temp_project_root("gate-after-finish");
        let running = register_via_gate(&root, "job_running", cmd(&["forge", "run"]));
        assert!(matches!(evaluate_gate(&root, None, unix_millis()).decision, GateDecision::Blocked { .. }));

        drop(running); // Drop 落 finished_at_ms 并释放活锁
        let gate = evaluate_gate(&root, None, unix_millis());
        assert_eq!(gate.decision, GateDecision::Allow, "对方结束了就该放行，否则门禁会永久锁死这个目录");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `BuildGuard::drop` 必须把 `finished_at_ms` 落盘——这是"别人结束了就该消失"的前提。
    /// 反证：Drop 里什么都不做的话，这条记录会一直停在"未结束"，配合活锁释放后判活为假，
    /// 提示倒是不报了，但记录本身永远留着，`prune` 也永远删不掉它（它看起来"从没结束"）。
    #[test]
    fn guard_drop时落盘结束时刻() {
        let root = temp_project_root("drop-finishes");
        let registration = register_via_gate(&root, "job_drop", cmd(&["forge", "run"]));
        assert!(registration.guard.finish(), "显式 finish 应该成功");
        let registry = BuildRegistry::load(&root).unwrap();
        let record = registry.builds.iter().find(|r| r.job_id == "job_drop").unwrap();
        assert!(record.finished_at_ms.is_some(), "finish() 之后记录必须带结束时刻");
        drop(registration);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── 损坏 / 不可读：不阻断，但要响 ─────────────────────────────────────────

    /// 注册表内容损坏 ⇒ **不返回 Err 阻断构建**，而是把损坏文件留档、从空表重建，并把这件事
    /// 写进 `warnings`（调用方据此响一声）。同时验证：留档文件还在（证据没被销毁）、
    /// 重建后的表能正常用。
    #[test]
    fn 注册表损坏时留档重建并给出警告_不阻断注册() {
        let root = temp_project_root("corrupt");
        let path = root.join(".forge").join("state");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("builds.json"), b"{ this is not json").unwrap();

        let registration = register_via_gate(&root, "job_after_corrupt", cmd(&["forge", "run"]));
        assert_eq!(registration.warnings.len(), 1, "损坏必须留下一条可打印的警告，不能静默：{:?}", registration.warnings);
        assert!(registration.warnings[0].contains("无法解析"), "警告要说清发生了什么：{:?}", registration.warnings);

        let quarantined: Vec<_> = std::fs::read_dir(&path)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("corrupt-"))
            .collect();
        assert_eq!(quarantined.len(), 1, "损坏的原文件必须被留档（不能删掉、也不能就地覆盖）：{quarantined:?}");
        assert_eq!(std::fs::read(path.join(&quarantined[0])).unwrap(), b"{ this is not json", "留档内容必须是原样字节");

        let registry = BuildRegistry::load(&root).unwrap();
        assert_eq!(registry.builds.len(), 1, "重建后的注册表应该正好有这次注册的那一条");
        assert_eq!(registry.builds[0].job_id, "job_after_corrupt");

        drop(registration);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 只读打不开注册表（这里是"路径被一个目录占住"造成的非 NotFound IO 错误）⇒ `register`
    /// 返回 `Err`，**不 panic**。调用方（`cli/run.rs`）据此打一声警告继续构建。
    #[test]
    fn 注册表读不出来时返回错误而不是panic_让调用方去响那一声() {
        let root = temp_project_root("unreadable");
        let path = root.join(".forge").join("state").join("builds.json");
        std::fs::create_dir_all(&path).unwrap(); // 目录占住了文件的位置

        // 这条要的是 `Err`，所以不走 helper（helper 会 expect）。
        let gate = evaluate_gate(&root, None, unix_millis());
        match gate.register(&root, "job_unreadable", cmd(&["forge", "run"])) {
            Ok(_) => panic!("注册表路径被目录占住时必须返回错误，让调用方去响那一声，而不是 panic 或静默成功"),
            Err(err) => assert!(!err.to_string().is_empty(), "错误必须有可读的信息，供调用方打印"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── prune ─────────────────────────────────────────────────────────────────

    #[test]
    fn prune保留活记录_已结束的只留最近若干条() {
        let root = temp_project_root("prune");
        let now = unix_millis();
        let mut registry = BuildRegistry { version: REGISTRY_VERSION, builds: Vec::new() };
        // 一条活的（有活锁）。
        let _guard = BuildGuard::acquire(&root, "job_alive").unwrap();
        registry.builds.push(BuildRecord {
            job_id: "job_alive".into(),
            pid: 1,
            command: Vec::new(),
            started_at_ms: now - 10_000_000,
            finished_at_ms: None,
            runner_id: None,
            runner_name: None,
        });
        // 30 条已结束的，越靠后的越新。
        for index in 0..30u64 {
            registry.builds.push(BuildRecord {
                job_id: format!("job_done_{index}"),
                pid: 1,
                command: Vec::new(),
                started_at_ms: now - 1_000_000 + index,
                finished_at_ms: Some(now - 1_000_000 + index),
                runner_id: None,
                runner_name: None,
            });
        }

        let dropped = registry.prune(&root, now);
        assert_eq!(dropped, 10, "30 条已结束的应该裁掉 10 条（KEEP_FINISHED={KEEP_FINISHED}）");
        assert_eq!(registry.builds.len(), 1 + KEEP_FINISHED);
        assert!(registry.builds.iter().any(|r| r.job_id == "job_alive"), "活着的记录永远不许被裁");
        assert!(registry.builds.iter().any(|r| r.job_id == "job_done_29"), "保留的必须是最近的");
        assert!(!registry.builds.iter().any(|r| r.job_id == "job_done_0"), "最旧的必须被裁掉");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 已结束但很久以前的记录（超过 `RETENTION_MS`）即使没到 `KEEP_FINISHED` 条数上限也要清掉。
    #[test]
    fn prune清掉超过保留期的已结束记录() {
        let root = temp_project_root("prune-retention");
        let now = unix_millis();
        let mut registry = BuildRegistry { version: REGISTRY_VERSION, builds: Vec::new() };
        registry.builds.push(BuildRecord {
            job_id: "job_ancient".into(),
            pid: 1,
            command: Vec::new(),
            started_at_ms: now.saturating_sub(RETENTION_MS + 1),
            finished_at_ms: Some(now.saturating_sub(RETENTION_MS + 1)),
            runner_id: None,
            runner_name: None,
        });
        let dropped = registry.prune(&root, now);
        assert_eq!(dropped, 1);
        assert!(registry.builds.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── 提示组装 ──────────────────────────────────────────────────────────────

    /// 提示里的"为什么"与"已经跑了多久 / 在哪台机器上"必须出现——否则用户没有依据去选
    /// 那三条出路，也不知道该等多久。
    #[test]
    fn 门禁提示带上原因_耗时与机器名() {
        let now = unix_millis();
        let live = vec![LiveBuild {
            job_id: "job_x".into(),
            pid: 9,
            started_at_ms: now - 5_000,
            command: cmd(&["forge", "run"]),
            runner_name: Some("runner-linux-3".into()),
        }];
        let notice = gate_message(&GateDecision::Blocked { live }, now);
        assert!(notice.iter().any(|line| line.contains(GATE_REASON)), "提示里缺少『为什么不能并发』：{notice:?}");
        assert!(notice.iter().any(|line| line.contains("5.0s")), "提示要带上已经跑了多久：{notice:?}");
        assert!(notice.iter().any(|line| line.contains("runner-linux-3")), "知道机器名就要打出来：{notice:?}");
        assert!(notice.iter().any(|line| line.contains("pid 9")), "pid 是让人认出那个终端的最快线索：{notice:?}");
    }

    #[test]
    fn command_line过长时截断且不炸在多字节边界上() {
        let long = vec!["a".repeat(300)];
        let live = LiveBuild { job_id: "job_y".into(), pid: 1, started_at_ms: 0, command: long, runner_name: None };
        let line = live.command_line();
        assert!(line.chars().count() <= 121, "截断后不该还超长: {}", line.chars().count());
        assert!(line.ends_with('…'));

        let cjk = vec!["中文参数".repeat(50)];
        let live = LiveBuild { job_id: "job_z".into(), pid: 1, started_at_ms: 0, command: cjk, runner_name: None };
        assert!(live.command_line().ends_with('…'), "多字节字符截断必须按字符而不是按字节，否则会 panic");
    }
}
