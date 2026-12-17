//! 「管理构建历史」MVP v1：隐藏（`~/.forge/ui/prefs.json`）+ 单条删除/回收站/撤销
//! （`history/.trash/<id>/`）。
//!
//! **意图**（Client Web 开发交接文档 §9 原话）：用户视角只有两个动词——**隐藏**（不想在
//! 列表里看到它，但别动我的东西，永远可逆）和**删除**（把这台机器上的记录清掉，释放磁盘，
//! 有撤销窗口 + 回收站）。两者严格分开。**manager 侧的 job 记录不受任何一方影响**——这一整块
//! 是纯 client 侧独立闭环，不需要等后端 manager 配合，也不经过 daemon 的调度/心跳路径。
//!
//! **本轮范围**（明确划定，超出的部分是下一轮）：
//! - ✅ 隐藏项目/目录（prefs.json 读写）
//! - ✅ 单条删除 + `.trash` 回收站 + 手动还原
//! - ✅ 回收站过期真删（[`gc_trash_core`]）与 CLI 命令 `forge history rm/restore/gc/trash`
//!   ——**没有后台定时任务**，"自动清空"仍然是显式命令触发的（`cli/history.rs`）
//! - ❌ 批量删除、"同时删除已拉到本机的产物"——留给后续轮次。
//!
//! **两条入口共用一份核心逻辑**（2026-09-15 重构）：本文件下半部分的 `*_core` 函数不依赖
//! axum，HTTP handler（daemon 里）与 CLI（`cli/history.rs`，没有 daemon 的进程）都调它们，
//! 各自把结果翻成自己的输出。**这不是优化，是前提**——两处各写一遍"拼路径 + 校验 id +
//! 判断终态"的结果不是"多几行代码"，是分叉：安全闸或拒删规则只要有一条路径漏了，
//! 那条路径就是漏洞，而且它不会报错（CLAUDE.md §67 / §㊽）。
//!
//! 三处安全/一致性要点（与本文件的写法直接对应，别改的时候漏掉）：
//! 1. **id 一律走 [`super::safe_job_id`] / [`super::resolve_job_dir`] / [`super::open_job`]**——
//!    不自己拼 `history.join(id)`，这条闸的存在理由见 `super::safe_job_id` 的文档注释
//!    （2026-09-11 reviewer 实测过真实的路径穿越）。
//! 2. **所有写端点先过 [`super::same_origin_write`]**，与本文件其余写端点（rerun/cancel/…）
//!    同一模型。⚠️ 这一条只约束 HTTP 入口：CSRF 防的是**浏览器跨站**，同机命令行进程
//!    （`forge history rm`）没有"被别的站点冒用已登录身份"这个威胁模型，故 CLI 不走它。
//! 3. **`.trash` 必须和 `pending` 一样被三处历史扫描跳过**——`list_jobs`（本模块外，
//!    `super::mod` 里）、`file_sink::usage_of`、`file_sink::cleanup_logs_of`；漏掉任何一处，
//!    回收站里的记录会重新"泄漏"回主列表 / 被误计入占用 / 被"清理日志"误删。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::UiState;

const PREFS_DIR: &str = "ui";
const PREFS_FILE: &str = "prefs.json";
/// 与 `list_jobs`/`file_sink` 里跳过的字面量保持同一个常量（三处必须逐字相同，
/// 写错一处的后果是那一处继续把回收站当正常记录处理，且不会有任何东西报错）。
/// `pub(crate)`：`ide::file_sink` 也要引用它（见该 crate 内的两处 `.trash` 跳过）。
pub(crate) const TRASH_DIR_NAME: &str = ".trash";
const DELETED_AT_FILE: &str = "deleted_at";
/// gc 真删一条时的**中间态后缀**：先把 `.trash/<id>` 原子地 rename 成 `.trash/<id>.gc-tmp`，
/// 再删那个临时名。为什么必须这样见 [`gc_remove_one`]。
/// [`trash_entries`] 会把这个后缀滤掉——它是 gc 的内部物，不是一条记录。
const GC_STAGING_SUFFIX: &str = ".gc-tmp";
/// 标记「这条记录删除前在 `history/pending/` 下」——还原时要放回原位置，不是随便放回
/// `history/<id>`：`pending/<runId>` 记录的是"提交阶段就失败"这一类，混进 `history/<id>`
/// 会让它看起来像一条正常 promote 过的记录。
const WAS_PENDING_FILE: &str = "was_pending";

/// 隐藏偏好。**本机独立闭环**：这个文件只影响这台机器上界面怎么过滤列表，不产生任何网络
/// 请求，manager 侧的 job 记录、其它机器上的观察台都看不到它、也不受它影响。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(super) struct Prefs {
    hidden_projects: Vec<String>,
    hidden_cwds: Vec<String>,
}

fn prefs_path(home: &Path) -> PathBuf {
    home.join(PREFS_DIR).join(PREFS_FILE)
}

/// 文件不存在（还没隐藏过任何东西）或解析失败，一律当作"空偏好"——第一次用不该 404、
/// 也不该因为一个坏文件让整个界面起不来。
fn load_prefs(home: &Path) -> Prefs {
    std::fs::read_to_string(prefs_path(home))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_prefs(home: &Path, prefs: &Prefs) -> std::io::Result<()> {
    let path = prefs_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(prefs).unwrap_or_default())
}

pub(super) async fn get_prefs(State(state): State<Arc<UiState>>) -> Response {
    Json(load_prefs(&state.home)).into_response()
}

/// `PUT` 整体替换（不是 merge）——界面每次都是把完整的隐藏名单发上来，语义简单；
/// 多标签页快速连续点击隐藏理论上可能互相覆盖（同一个已知取舍，交给下一轮做防抖/串行化，
/// 不在本轮范围）。
pub(super) async fn put_prefs(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(prefs): Json<Prefs>,
) -> Response {
    if !super::same_origin_write(&headers) {
        return super::csrf_forbidden();
    }
    match save_prefs(&state.home, &prefs) {
        Ok(()) => Json(prefs).into_response(),
        Err(err) => super::failure(StatusCode::INTERNAL_SERVER_ERROR, format!("写 prefs.json 失败: {err}")),
    }
}

/// 这条记录删除前是否躺在 `history/pending/` 下（还原时要放回同一层级）。
fn was_in_pending(dir: &Path) -> bool {
    dir.parent().and_then(|p| p.file_name()).map(|n| n == "pending").unwrap_or(false)
}

// ── 核心逻辑：不依赖 axum ────────────────────────────────────────────────────
//
// 下面这一层是 HTTP handler 与 `forge history`（`cli/history.rs`）**共用的同一份实现**。
// 放在这里而不是各写一遍的理由见模块头。上游是 `super::open_job`（内含 `safe_job_id`
// 那条路径闸）、下游是两条入口各自的输出映射——**核心函数只回答"这件事成没成、为什么
// 没成"，不回答"该回 HTTP 几几几"或"该退出几"**（同一个原因在不同入口的措辞本来就不同，
// 让核心函数去管会把它绑死在一种呈现上）。

/// `history/.trash/`。三处（delete / restore / list / gc）都从这里取，不各拼一遍。
fn trash_root(home: &Path) -> PathBuf {
    home.join("history").join(TRASH_DIR_NAME)
}

/// `.trash/` 下所有**目录**。非目录一律跳过——`.trash` 里出现文件说明别的地方写错了，
/// 不该被当成一条记录（列表会把它渲染成一条空记录，gc 更会去删它）。
///
/// gc 的中间态（`<id>.gc-tmp`）同样滤掉——不滤的话它会以 `<id>.gc-tmp` 这个**假 id**
/// 出现在 `forge history trash` 里，而"多了一条奇怪的记录"与"这条记录真的长这样"同形。
fn trash_entries(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(trash_root(home)) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| !is_gc_staging(p))
        .collect()
}

/// 这个名字是不是 gc 的中间态。按**后缀**判，不按"目录里有没有那个文件"判——判据要在
/// 名字上就地可判，否则一个恰好也长成那样、但内容不完整的真实条目会被漏掉。
fn is_gc_staging(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().ends_with(GC_STAGING_SUFFIX))
}

fn dir_name(path: &Path) -> Option<String> {
    path.file_name().map(|n| n.to_string_lossy().to_string())
}

/// [`delete_job_core`] 的失败分类。**只分类，不带 HTTP 状态码 / 退出码**——那是调用点的事
/// （`super::JobAccessError` 的文档注释里写过同一条理由：同一个原因在不同 handler 上想给
/// 不同措辞时，不该回去改前置函数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeleteJobError {
    /// 没有这条记录（含 id 不合法——安全闸在 `open_job` 里，不在这里重做一遍）。
    NotFound,
    /// 记录在，但 meta.json 解析不了。
    CorruptMeta,
    /// 这条记录还在进行中，拒绝删除。
    InProgress,
    /// 回收站里已经有一条同 id 的记录。
    TrashOccupied,
    /// 落盘失败（建目录 / rename），带一条**已经拼好的**用户可读措辞。
    Io(String),
}

impl From<super::JobAccessError> for DeleteJobError {
    fn from(err: super::JobAccessError) -> Self {
        match err {
            super::JobAccessError::NotFound => Self::NotFound,
            super::JobAccessError::CorruptMeta => Self::CorruptMeta,
            // 够不到：`open_job` 只有上面两条出口（`NoCwd` 来自 `job_cwd`，那条路不经过
            // 这里）。真到了就按"meta 不可用"报，不为一个够不到的分支发明第三种措辞。
            super::JobAccessError::NoCwd => Self::CorruptMeta,
        }
    }
}

/// 删除成功的结果。CLI 用它打「已移入回收站：<id>」，HTTP handler 用它拼 JSON。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeleteOutcome {
    pub id: String,
    /// 删除前它躺在 `history/pending/` 下（还原时会放回那里）。
    pub was_pending: bool,
}

/// 单条删除：`history/<id>`（或 `history/pending/<id>`）整目录 `rename` 到
/// `history/.trash/<id>/`，旁边写一个 `deleted_at`（RFC3339 文本）。**不真的删任何字节**——
/// 真删是回收站的还原窗口过期之后的事（[`gc_trash_core`]）。
///
/// 进行中的记录直接拒绝：MVP 范围内不做"批量时跳过继续处理其余"那一套，单条删除时
/// 前端理应已经把按钮禁用了，这里是最后一道防线，不是主要交互路径。
pub(crate) fn delete_job_core(home: &Path, id: &str) -> Result<DeleteOutcome, DeleteJobError> {
    let (dir, meta) = super::open_job(home, id)?;
    // 🔴 从这里到 `rename` 之间**不许插入任何新逻辑**（CLAUDE.md §115：缺陷长在接缝上）：
    // `rename` 是这次操作唯一的原子步骤，而"判断非终态"与"执行 rename"之间的每一步都在
    // 放大那个窗口——加进来的一段 `is_dir()` 或者一次读盘，就足够让"刚判断完就被 promote/
    // 刚判断完就开始跑"的竞态从"极窄"变成"真的会发生"。
    if !super::is_terminal_status(meta["status"].as_str()) {
        return Err(DeleteJobError::InProgress);
    }
    let was_pending = was_in_pending(&dir);
    let trash_root = trash_root(home);
    if let Err(err) = std::fs::create_dir_all(&trash_root) {
        return Err(DeleteJobError::Io(format!("创建回收站目录失败: {err}")));
    }
    let dest = trash_root.join(id);
    if dest.exists() {
        // 理论上不会撞（还原会清空这个目录名），撞上了就是别的地方出了问题——明确报错，
        // 不覆盖（覆盖 = 悄悄丢掉回收站里已有的那一份，用户以为还能撤销，其实已经没了）。
        return Err(DeleteJobError::TrashOccupied);
    }
    if let Err(err) = std::fs::rename(&dir, &dest) {
        return Err(DeleteJobError::Io(format!("移入回收站失败: {err}")));
    }
    // rename 是这次操作里唯一"要紧"的一步，已经成功；下面两个标记文件是尽力而为，
    // 写失败不影响"删除已生效"这个结果——只是还原时的体验会差一点（拿不到删除时间/
    // 找不到 was_pending 标记时按"非 pending"处理，见 restore_job_core）。
    let _ = std::fs::write(dest.join(DELETED_AT_FILE), Utc::now().to_rfc3339());
    if was_pending {
        let _ = std::fs::write(dest.join(WAS_PENDING_FILE), "");
    }
    Ok(DeleteOutcome { id: id.to_string(), was_pending })
}

/// [`restore_job_core`] 的失败分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestoreJobError {
    /// 回收站里没有这条记录（含 id 不合法）。
    NotFound,
    /// 目标位置已经有一条同 id 的记录。
    DestOccupied,
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestoreOutcome {
    pub id: String,
    pub was_pending: bool,
}

/// 还原：`history/.trash/<id>` → `history/<id>`（或 `history/pending/<id>`，取决于
/// [`WAS_PENDING_FILE`] 标记）。
pub(crate) fn restore_job_core(home: &Path, id: &str) -> Result<RestoreOutcome, RestoreJobError> {
    // 回收站不在 `resolve_job_dir` 的解析范围内，这里要单独走一遍同一条安全闸
    // （`safe_job_id`）——不能因为换了个目录名就漏掉路径校验。
    if !super::safe_job_id(id) {
        return Err(RestoreJobError::NotFound);
    }
    let trash_dir = trash_root(home).join(id);
    if !trash_dir.is_dir() {
        return Err(RestoreJobError::NotFound);
    }
    let was_pending = trash_dir.join(WAS_PENDING_FILE).is_file();
    let dest_parent = if was_pending {
        home.join("history").join("pending")
    } else {
        home.join("history")
    };
    if let Err(err) = std::fs::create_dir_all(&dest_parent) {
        return Err(RestoreJobError::Io(format!("创建目录失败: {err}")));
    }
    let dest = dest_parent.join(id);
    if dest.exists() {
        return Err(RestoreJobError::DestOccupied);
    }
    // 先 rename 整个目录（含标记文件）再清理标记——顺序反了的话，rename 一旦失败会留下
    // 一个已经丢了标记的回收站条目，下次还原会错误地按"非 pending"处理。这个顺序保证
    // rename 失败时回收站目录完全没被动过，可以直接重试。
    if let Err(err) = std::fs::rename(&trash_dir, &dest) {
        return Err(RestoreJobError::Io(format!("还原失败: {err}")));
    }
    let _ = std::fs::remove_file(dest.join(DELETED_AT_FILE));
    let _ = std::fs::remove_file(dest.join(WAS_PENDING_FILE));
    Ok(RestoreOutcome { id: id.to_string(), was_pending })
}

/// 回收站里的一条。字段就是两条入口都要的东西（列表展示 + gc 判断要不要删）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrashItem {
    pub id: String,
    /// `deleted_at` 文件的**原文**（缺失 → `None`）。这里刻意不做时间解析：解析不出来
    /// 在 gc 里要被区别对待（保留 + 如实报出），列表只负责展示。
    pub deleted_at: Option<String>,
    pub bytes: u64,
    pub command: Value,
    pub cwd: Value,
    pub project: Value,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TrashListing {
    pub items: Vec<TrashItem>,
    pub bytes: u64,
}

/// 读回收站里一条记录的展示字段。`id` 由调用方给（就是目录名），不在这里重新推导。
fn read_trash_item(path: &Path, id: String) -> TrashItem {
    let meta = std::fs::read_to_string(path.join(super::META_FILE))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    TrashItem {
        id,
        deleted_at: std::fs::read_to_string(path.join(DELETED_AT_FILE)).ok(),
        bytes: crate::ide::file_sink::dir_size(path),
        command: meta["command"].clone(),
        cwd: meta["cwd"].clone(),
        project: meta["project"].clone(),
    }
}

/// 回收站列表：`history/.trash/*` 每条读 meta（同 `list_jobs` 的读法）+ 删除时间 + 目录体积。
pub(crate) fn list_trash_core(home: &Path) -> TrashListing {
    let mut items: Vec<TrashItem> = Vec::new();
    let mut bytes: u64 = 0;
    for path in trash_entries(home) {
        let Some(id) = dir_name(&path) else {
            continue;
        };
        let item = read_trash_item(&path, id);
        bytes += item.bytes;
        items.push(item);
    }
    items.sort_by(|a, b| {
        b.deleted_at
            .as_deref()
            .unwrap_or("")
            .cmp(a.deleted_at.as_deref().unwrap_or(""))
    });
    TrashListing { items, bytes }
}

/// 被 [`gc_trash_core`] 真删掉的一条。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GcRemovedItem {
    pub id: String,
    pub bytes: u64,
    pub deleted_at: String,
}

/// [`gc_trash_core`] 的结果。**四个"没删"的桶分开记**（而不是一个计数）：它们的成因和
/// 用户下一步动作完全不同——年轻（等几天）、窗口无效（把 `--days` 改小）、没有删除时间
/// （无法判断，要看一眼）、删除失败（要去看权限/占用），合成一个数字就等于把四种情况
/// 都说成"没删"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GcOutcome {
    pub removed: Vec<GcRemovedItem>,
    /// 删除时间还在窗口之内的（"太年轻"）⇒ 等几天再来。
    pub kept_recent: usize,
    /// 🔴 **窗口本身算不出来**（`--days` 超出 `chrono::Duration` 的表达范围）的条数。
    /// 与 `kept_recent` **分开记**：那个桶告诉用户"等几天再来"，这个桶要告诉用户
    /// "把 `--days` 改小"——并成一个数字等于把下一步动作说错（CLAUDE.md §117：
    /// 二元判定的"否则"分支会吞掉第三类值，而吞得悄无声息）。
    pub kept_uncapped: usize,
    /// 读不出可用的删除时间 ⇒ 一律保留并如实列出。
    pub kept_undated: Vec<String>,
    /// 删除失败的（权限/占用/只读……），带原因。
    pub failures: Vec<(String, String)>,
    /// 动手时已经被**别处**移走的（网页上的「还原」/ 另一个 CLI）⇒ **不是失败**，
    /// 但也不该沉默：用户需要知道"回收站里的条数变化不全是 gc 干的"。
    pub gone_elsewhere: Vec<String>,
}

impl GcOutcome {
    pub(crate) fn freed_bytes(&self) -> u64 {
        self.removed.iter().map(|r| r.bytes).sum()
    }
}

/// `deleted_at` 由 [`delete_job_core`] 用 `Utc::now().to_rfc3339()` 写，读回来按同一格式解析。
/// 解析不出来 → `None`（调用方一律保守处理，不在这里替它猜）。
fn parse_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// 真删回收站里删除时间超过 `older_than_days` 天的记录（`remove_dir_all`，**不可撤销**）。
///
/// `now` 由调用方传入而不是在这里读时钟——单测据此不依赖运行测试那一刻的真实日期，跟
/// `cli/jobs.rs::format_relative_time` 是同一条约定（时钟由调用方给，不是自己读）。
///
/// 🔴 **拿不准就留**：没有 `deleted_at` 文件、内容不是 RFC3339、或时间还在窗口内，一律保留。
/// 判据是"这个动作可不可以撤销"——回收站本来就是为了兜住误删，一条连删除时间都读不出来的
/// 记录更不该被自动清掉。`older_than_days = 0` 的语义是"所有能确定删除时间的都清掉"
/// （严格大于 0 天 ⇒ 只要有正年龄就命中），CLI 的 help 里写明了这一条。
pub(crate) fn gc_trash_core(home: &Path, older_than_days: u64, now: DateTime<Utc>) -> GcOutcome {
    let mut outcome = GcOutcome {
        removed: Vec::new(),
        kept_recent: 0,
        kept_uncapped: 0,
        kept_undated: Vec::new(),
        failures: Vec::new(),
        gone_elsewhere: Vec::new(),
    };
    // 天数换算失败（`u64` 超出 `chrono::Duration` 的表达范围）⇒ 没有任何一条"老到该删"，
    // 全部保留。不为一个用户敲了天文数字的输入 panic。
    let cutoff = i64::try_from(older_than_days)
        .ok()
        .and_then(chrono::Duration::try_days)
        .and_then(|days| now.checked_sub_signed(days));
    for path in trash_entries(home) {
        let Some(id) = dir_name(&path) else {
            continue;
        };
        let raw = std::fs::read_to_string(path.join(DELETED_AT_FILE)).ok();
        let Some(deleted_at) = raw.as_deref().and_then(parse_rfc3339) else {
            outcome.kept_undated.push(id);
            continue;
        };
        // 🔴 窗口**算不出来**时一条都不删，且必须落进**它自己的桶**——并进 `kept_recent`
        // 会让输出写成"保留 N 条未满 <天文数字> 天"，而用户的下一步动作其实是"把 --days 改小"，
        // 完全不是"等几天"（§117：二元判定的"否则"分支吞掉了第三类值，吞得悄无声息）。
        let Some(cutoff) = cutoff else {
            outcome.kept_uncapped += 1;
            continue;
        };
        // 只有 cutoff 算得出来、且这条确实比它更老时才删。
        if deleted_at >= cutoff {
            outcome.kept_recent += 1;
            continue;
        }
        match gc_remove_one(&path) {
            GcRemoveResult::Removed(bytes) => outcome.removed.push(GcRemovedItem {
                id,
                bytes,
                deleted_at: raw.unwrap_or_default(),
            }),
            GcRemoveResult::GoneElsewhere => outcome.gone_elsewhere.push(id),
            GcRemoveResult::Failed(reason) => outcome.failures.push((id, reason)),
        }
    }
    outcome
}

/// [`gc_remove_one`] 的三种结局。**互相可区分是这里的全部意义**：它们的用户可见后果完全
/// 相反（一个要去看权限/占用、一个什么都不用做、一个是"删了"）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum GcRemoveResult {
    /// 真删掉了，带释放的字节数。
    Removed(u64),
    /// 这条**在我们动手的这几毫秒里被别处移走了**（网页上的「还原」/ 另一个 CLI 的
    /// `rm`/`restore`）。不是失败——那条记录确实不在回收站了，只是不是我们删的。
    GoneElsewhere,
    /// 真删不掉，带原因。
    Failed(String),
}

/// 真删回收站里的一条。
///
/// ## 为什么先 rename 到一个 `.gc-tmp` 再删（2026-09-15 复核提出）
/// [`trash_entries`] 取样与 `remove_dir_all` 之间**不是原子的**，而这套系统的回收站有两个
/// 写入口（网页上的「还原」、命令行 `forge history rm/restore`）。两者并发时直接
/// `remove_dir_all` 有两个后果，**两个都不响**：
///
/// - 轻的：那条其实被成功地还原走了，终端却报「✕ 删除失败：…」并退出 `Infra(3)`
///   ——用户会去查一个不存在的问题（CLAUDE.md §㉞：不是不说话，是说了但说错了）；
/// - 🔴 重的：`remove_dir_all` 已经删掉一部分文件、`restore` 的 `rename` **仍然会成功**
///   ⇒ 还原回来的是一条**残缺的记录，且没有任何东西报错**。这条路径不可逆。
///
/// ⇒ rename 是原子的：谁先谁赢，输的那一方拿到 `NotFound`。把 `NotFound` 归到
/// [`GcRemoveResult::GoneElsewhere`]、其它错误归到 [`GcRemoveResult::Failed`]，
/// 三种结局因此互相可区分。
///
/// ⚠️ **诚实边界**：`.gc-tmp` 是两次相邻系统调用之间的中间态。进程恰好在这之间被 `kill -9`
/// 会留下一个 `<id>.gc-tmp` 目录，它**不会再被自动清理**（[`trash_entries`] 把它滤掉了，
/// 所以 `forge history trash` / `gc` / `restore` 都看不见它），要人工 `rm -rf`。
/// 这里选"留一个看不见的目录"而不是"让它出现在回收站列表里"——后者会被当成一条真记录
/// （用户读到 `<id>.gc-tmp` 这个假 id），而那与"这条记录真的长这样"同形，
/// **更容易被当成真数据去处理**。删不掉时则会把它**放回原名**（见下），不留残骸。
fn gc_remove_one(path: &Path) -> GcRemoveResult {
    // 从 `OsStr` 直接拼后缀，不经 `String` 往返——回收站目录名理论上可以是非 UTF-8 字节，
    // 走一趟 `to_string_lossy` 会把它改掉，那是"改名之后再删"里最不该发生的事。
    let mut staging = path.as_os_str().to_os_string();
    staging.push(GC_STAGING_SUFFIX);
    let staging = PathBuf::from(staging);
    if let Err(err) = std::fs::rename(path, &staging) {
        return if err.kind() == std::io::ErrorKind::NotFound {
            GcRemoveResult::GoneElsewhere
        } else {
            GcRemoveResult::Failed(err.to_string())
        };
    }
    let bytes = crate::ide::file_sink::dir_size(&staging);
    match std::fs::remove_dir_all(&staging) {
        Ok(()) => GcRemoveResult::Removed(bytes),
        Err(err) => {
            // 删不掉就**放回原名**：留在 `.gc-tmp` 里会被 `trash_entries` 滤掉，
            // 一条"删不掉的记录"就此隐身（列表、下一次 gc 都再也看不到它）。
            // 放回失败只能是更底层的问题，那时它确实只能留在临时名上——但那条路要
            // 两次系统调用同时失败，不在这里再堆一层处置。
            let _ = std::fs::rename(&staging, path);
            GcRemoveResult::Failed(err.to_string())
        }
    }
}

// ── HTTP handler：CSRF 闸 + 把核心结果翻成 Response ──────────────────────────

pub(super) async fn delete_job(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !super::same_origin_write(&headers) {
        return super::csrf_forbidden();
    }
    match delete_job_core(&state.home, &id) {
        Ok(outcome) => Json(serde_json::json!({"ok": true, "id": outcome.id, "trashed": true}))
            .into_response(),
        Err(err) => delete_failure(err),
    }
}

/// [`DeleteJobError`] → HTTP。**状态码与措辞在这里**，不在核心函数里。
fn delete_failure(err: DeleteJobError) -> Response {
    match err {
        DeleteJobError::NotFound => super::failure(StatusCode::NOT_FOUND, "没有这个构建"),
        DeleteJobError::CorruptMeta => super::failure(StatusCode::INTERNAL_SERVER_ERROR, "meta.json 损坏"),
        DeleteJobError::InProgress => {
            super::failure(StatusCode::CONFLICT, "这条记录还在进行中，先取消再删")
        }
        DeleteJobError::TrashOccupied => {
            super::failure(StatusCode::CONFLICT, "回收站里已经有一条同 id 的记录，请先处理它")
        }
        DeleteJobError::Io(message) => super::failure(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

pub(super) async fn restore_job(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !super::same_origin_write(&headers) {
        return super::csrf_forbidden();
    }
    match restore_job_core(&state.home, &id) {
        Ok(outcome) => Json(serde_json::json!({"ok": true, "id": outcome.id})).into_response(),
        Err(err) => restore_failure(err),
    }
}

fn restore_failure(err: RestoreJobError) -> Response {
    match err {
        RestoreJobError::NotFound => super::failure(StatusCode::NOT_FOUND, "没有这条回收站记录"),
        RestoreJobError::DestOccupied => {
            super::failure(StatusCode::CONFLICT, "目标位置已经存在同 id 的记录，无法还原")
        }
        RestoreJobError::Io(message) => super::failure(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

pub(super) async fn list_trash(State(state): State<Arc<UiState>>) -> Response {
    Json(list_trash_core(&state.home)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    /// 与 `super::tests`（`mod.rs`）同一套约定：`std::env::temp_dir()` 下按 pid+序号 拼一个
    /// 唯一目录，先 `remove_dir_all` 保证干净。不引入 `tempfile` 依赖——这个仓库到目前为止
    /// 全部测试都用这一种手写方式。
    fn fresh_home(tag: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let home = std::env::temp_dir().join(format!("forge-client-test-history-manage-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    #[test]
    fn prefs_roundtrip_and_missing_file_defaults_to_empty() {
        let home = fresh_home("roundtrip");
        assert_eq!(load_prefs(&home), Prefs::default());

        let prefs = Prefs {
            hidden_projects: vec!["proj-a".to_string()],
            hidden_cwds: vec!["/tmp/x".to_string(), "/tmp/y".to_string()],
        };
        save_prefs(&home, &prefs).unwrap();
        assert_eq!(load_prefs(&home), prefs);
    }

    #[test]
    fn corrupt_prefs_file_falls_back_to_default_not_panic() {
        let home = fresh_home("corrupt");
        std::fs::create_dir_all(home.join(PREFS_DIR)).unwrap();
        std::fs::write(prefs_path(&home), b"not json").unwrap();
        assert_eq!(load_prefs(&home), Prefs::default());
    }

    #[test]
    fn was_in_pending_detects_pending_parent_only() {
        assert!(was_in_pending(Path::new("/home/.forge/history/pending/run123")));
        assert!(!was_in_pending(Path::new("/home/.forge/history/job123")));
        assert!(!was_in_pending(Path::new("/home/.forge/history/pending"))); // 自身，不是子项
    }

    /// 造一条回收站记录：目录 + meta（字段取 `ui/mod.rs` 测试里 `write_terminal_job` 的形状）
    /// + 一个删除时间。`deleted_at = None` ⇒ **不写**那个文件（模拟"读不出删除时间"）。
    fn write_trashed(home: &Path, id: &str, deleted_at: Option<&str>) {
        let dir = trash_root(home).join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(super::super::META_FILE),
            serde_json::json!({
                "jobId": id, "project": "demo", "cwd": home.display().to_string(),
                "command": ["echo", "done"], "status": "succeeded", "startedAt": 1788000000000u64,
            })
            .to_string(),
        )
        .unwrap();
        if let Some(raw) = deleted_at {
            std::fs::write(dir.join(DELETED_AT_FILE), raw).unwrap();
        }
    }

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339).unwrap().with_timezone(&Utc)
    }

    /// 🔴 **这是本次唯一不可逆的动作**（`remove_dir_all` 真删字节），所以断言落在磁盘上：
    /// "返回的成功计数"和"那些目录真的没了"是两件事，只看前者的实现照样能通过。
    /// `now` 由测试传入（不读真实时钟）⇒ 这条断言不会因为"跑测试的那天"而漂移。
    #[test]
    fn gc_removes_only_entries_older_than_the_window() {
        let home = fresh_home("gc-window");
        write_trashed(&home, "job_8d", Some("2026-09-07T12:00:00+00:00"));
        write_trashed(&home, "job_6d", Some("2026-09-09T12:00:00+00:00"));

        let outcome = gc_trash_core(&home, 7, at("2026-09-15T12:00:00Z"));

        let removed: Vec<&str> = outcome.removed.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(removed, vec!["job_8d"], "只该删满 8 天那条");
        assert!(
            !trash_root(&home).join("job_8d").exists(),
            "被清掉的必须真的从磁盘上消失——这正是 gc 与 delete 的区别（delete 只 rename）"
        );
        assert!(trash_root(&home).join("job_6d").is_dir(), "6 天那条还在窗口内");
        assert_eq!(outcome.kept_recent, 1);
        assert!(outcome.freed_bytes() > 0, "释放体积要来自真实目录体积，不是 0");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 窗口边界：正好 7 天**整**的留下（判据是"超过 N 天"，不是"满 N 天"）。
    /// 差一个小时的那条则要删掉——两条例子的区别只有 1 小时，用来钉住比较的是时间而不是日期。
    #[test]
    fn gc_uses_hours_not_calendar_days_at_the_window_edge() {
        let home = fresh_home("gc-edge");
        let now = at("2026-09-15T12:00:00Z");
        write_trashed(&home, "job_exact", Some("2026-09-08T12:00:00+00:00"));
        write_trashed(&home, "job_just_over", Some("2026-09-08T11:00:00+00:00"));

        let outcome = gc_trash_core(&home, 7, now);

        let removed: Vec<&str> = outcome.removed.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(removed, vec!["job_just_over"], "多出 1 小时就该删；正好 7 天整的不算「超过」");
        assert_eq!(outcome.kept_recent, 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 读不出删除时间的一律保留，并**逐条如实列出**——静默留下一堆条目会让用户以为 gc 没生效
    /// （CLAUDE.md §㊽：把"错了但什么都不响"变成会响的东西）。三种"读不出"都要覆盖：
    /// 文件缺失、内容不是时间戳、文件在但是空的。
    #[test]
    fn gc_keeps_every_entry_it_cannot_date_and_reports_which_ones() {
        let home = fresh_home("gc-undated");
        write_trashed(&home, "job_no_file", None);
        write_trashed(&home, "job_garbage", Some("上周二"));
        write_trashed(&home, "job_blank", Some(""));

        // 窗口给 0 天——"能确定时间的都该删"，这样"没删"就只可能来自"读不出时间"。
        let outcome = gc_trash_core(&home, 0, Utc::now());

        assert!(outcome.removed.is_empty(), "读不出时间的条目一条都不许删");
        let mut undated = outcome.kept_undated.clone();
        undated.sort();
        assert_eq!(undated, vec!["job_blank", "job_garbage", "job_no_file"]);
        assert!(trash_root(&home).join("job_no_file").is_dir());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 回收站根目录不存在（从没删过东西）⇒ 空结果，不是错误；天数大到换算不出来
    /// （`u64::MAX`）⇒ 全部保留，**不 panic**——为一个"用户敲了天文数字"的输入崩掉，
    /// 是在把一次无害的误用放大成一次失败。
    ///
    /// 🔴 而且这条要落进**它自己的桶**（`kept_uncapped`）而不是 `kept_recent`：
    /// 两者的下一步动作相反（改 `--days` vs 等几天）。反证锚点就在下面这行
    /// `kept_recent == 0`——只断言 `removed.is_empty()` 的话，把两类并成一个计数的实现
    /// 照样能过，而它给用户的是一句「保留 1 条未满 18446744073709551615 天」。
    ///
    /// 🔴 **这条防线只有这一条测试**（mutation 实测：把 `kept_uncapped += 1` 改回
    /// `kept_recent += 1` ⇒ 全 crate 1001 passed / **1 failed，就是这条**）。
    #[test]
    fn gc_no_ops_on_a_missing_trash_root_and_on_an_unsustainable_window() {
        let home = fresh_home("gc-noop");
        assert!(gc_trash_core(&home, 7, Utc::now()).removed.is_empty());

        write_trashed(&home, "job_a", Some("2020-01-01T00:00:00+00:00"));
        let outcome = gc_trash_core(&home, u64::MAX, Utc::now());
        assert!(outcome.removed.is_empty(), "天数换算不出来时全部保留");
        assert_eq!(outcome.kept_uncapped, 1, "「窗口算不出来」要落进它自己的桶");
        assert_eq!(outcome.kept_recent, 0, "不能并进「未满 N 天」——那会把下一步动作说成「等几天」");
        assert!(outcome.failures.is_empty(), "保留不是失败");
        assert!(trash_root(&home).join("job_a").is_dir());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `.trash` 下的**非目录**不该被当成一条记录：列表会把它渲染成一条空记录，gc 更会去删它。
    #[test]
    fn trash_helpers_ignore_plain_files_in_the_trash_root() {
        let home = fresh_home("gc-files");
        let root = trash_root(&home);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("stray.txt"), "x").unwrap();
        write_trashed(&home, "job_a", Some("2020-01-01T00:00:00+00:00"));

        assert_eq!(list_trash_core(&home).items.len(), 1, "列表只该看见那一个目录");
        assert_eq!(gc_trash_core(&home, 1, Utc::now()).removed.len(), 1);
        assert!(root.join("stray.txt").is_file(), "非目录不受 gc 影响");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// gc 的中间态（`<id>.gc-tmp`）**不是一条记录**：它出现在列表里会以 `<id>.gc-tmp`
    /// 这个**假 id** 被用户读到，而"多了一条奇怪的记录"与"这条记录真的长这样"同形。
    /// 它出现在 gc 里更糟——会被当成一条"太年轻"的记录反复保留。
    ///
    /// 🔴 **这条防线只有这一条测试**（mutation 实测：删掉 `trash_entries` 里的
    /// `!is_gc_staging` 那个 filter ⇒ 全 crate 1001 passed / **1 failed，就是这条**）。
    /// 改它之前先看清：没有第二条会补位。
    #[test]
    fn trash_entries_hides_gc_staging_leftovers() {
        let home = fresh_home("gc-staging");
        write_trashed(&home, "job_a", None); // 读不出时间 ⇒ 一定被保留，便于断言桶
        let root = trash_root(&home);
        std::fs::create_dir_all(root.join("job_b.gc-tmp")).unwrap();

        assert_eq!(list_trash_core(&home).items.len(), 1, "中间态不该进回收站列表");
        let outcome = gc_trash_core(&home, 0, Utc::now());
        assert_eq!(outcome.kept_undated, vec!["job_a".to_string()]);
        assert!(
            outcome.kept_recent == 0 && outcome.kept_uncapped == 0 && outcome.removed.is_empty(),
            "中间态不该被算进任何一个桶，实际: {outcome:?}"
        );
        assert!(root.join("job_b.gc-tmp").is_dir(), "滤掉 ≠ 删掉：它还在盘上（要人工清理）");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 🔴 **三种结局必须互相可区分**——这正是一次真实并发（网页点「还原」+ 终端跑 `gc`）
    /// 会走到的分支，而它们的用户可见后果完全相反：一个要去看权限/占用、一个什么都不用做、
    /// 一个是"删了"。合成"删不掉"一种的话，用户会去查一个不存在的问题（§㉞）。
    ///
    /// 这条同时钉住 [`gc_remove_one`] 的两条实现细节：先 rename 后删（`NotFound` 因此
    /// 归到 `GoneElsewhere`）、以及**删不掉时把条目放回原名**（留在 `.gc-tmp` 里会被
    /// `trash_entries` 滤掉，一条"删不掉的记录"就此隐身）。
    ///
    /// 🔴 **这条防线只有这一条测试**（mutation 实测：把 `NotFound` 那支并进 `Failed`
    /// ⇒ 全 crate 1001 passed / **1 failed，就是这条**）。
    ///
    /// 🔴 **`#[cfg(unix)]` 的理由：这条测试靠 `chmod` 造"真删不掉"**（`PermissionsExt::set_mode(0o555)`
    /// 把父目录设成只读 ⇒ `rename` 拿不到写权限），而这个语义在 Windows 上**不存在**
    /// （`std::os::unix::fs::PermissionsExt` 编不出来，只读属性也不阻止删除）⇒ 不 gate 的话
    /// Windows 的 lib 测试目标**编不过**（`E0433` + `E0599`，2026-09-16 在 winTestHost 上实测）。
    /// **这不是削弱覆盖**：gate 掉的是"Windows 上没有可测之物"。
    /// ⚠️ 注意它前面那支（路径已经不在了 ⇒ `GoneElsewhere`）**本身是跨平台的**，这条 gate 会
    /// 连带把它一起关掉。**2026-09-16 reviewer 复核后改准**：把那支**拆成独立测试是零成本的**
    /// （一次纯搬运）；贵的是**把它接进 CI**——`test-client-windows` 跑的是 10 组白名单过滤器，
    /// 新增一条要同时改 `.gitlab-ci.yml` 的调用点和预期条数。⇒ 「要不要覆盖 Windows」是一个
    /// **关于接进 CI 的决定**，不是拆分本身难。
    #[cfg(unix)]
    #[test]
    fn gc_remove_one_separates_a_missing_entry_from_a_real_failure() {
        use std::os::unix::fs::PermissionsExt;

        let home = fresh_home("gc-classify");
        // ① 动手时路径已经不在了（别处把它移走）⇒ 不是失败。
        assert_eq!(
            gc_remove_one(&trash_root(&home).join("job_gone")),
            GcRemoveResult::GoneElsewhere
        );

        // ② 真删不掉：父目录只读 ⇒ rename 拿不到写权限，既不是"不在了"也不是"删了"。
        write_trashed(&home, "job_locked", Some("2020-01-01T00:00:00+00:00"));
        let root = trash_root(&home);
        let restore_perms = |mode: u32| {
            let mut perms = std::fs::metadata(&root).unwrap().permissions();
            perms.set_mode(mode);
            std::fs::set_permissions(&root, perms).unwrap();
        };
        restore_perms(0o555); // r-x：可进入、不可写

        // 🔴 正对照：先证明"权限真的拦住了"。**以 root 跑时 chmod 拦不住任何东西**
        // （root 无视权限位），那种情况下这一支会静默给出假绿——与其如此，不如当场说清楚。
        if std::fs::write(root.join("__probe"), b"x").is_ok() {
            let _ = std::fs::remove_file(root.join("__probe"));
            restore_perms(0o755);
            let _ = std::fs::remove_dir_all(&home);
            eprintln!(
                "⚠ gc_remove_one_separates…: 当前身份无视权限位（多半是 root），\
                 「真删不掉」这一支测不了——跳过，本次不产生结论"
            );
            return;
        }

        match gc_remove_one(&root.join("job_locked")) {
            GcRemoveResult::Failed(reason) => {
                assert!(!reason.is_empty(), "失败必须带回原因（CLI 要把它打给用户）");
            }
            other => panic!("只读父目录下应当报失败，实际: {other:?}"),
        }
        assert!(root.join("job_locked").is_dir(), "删除失败后条目必须还在盘上");
        assert!(
            std::fs::read_dir(&root)
                .unwrap()
                .filter_map(|e| e.ok())
                .all(|e| !is_gc_staging(&e.path())),
            "删除失败时必须把条目放回原名，不能留下 .gc-tmp 残骸（那会就此隐身）"
        );

        restore_perms(0o755);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 回收站里已有同 id 时**拒绝，并保证两边都原封不动**——覆盖 = 悄悄丢掉回收站里那一份，
    /// 用户以为还能撤销，其实已经没了。HTTP 那层回 409、CLI 回 `Usage(2)`，分类从这里来。
    #[test]
    fn delete_job_core_refuses_when_the_trash_already_holds_that_id() {
        let home = fresh_home("occupied");
        let live = home.join("history").join("job_dup");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(
            live.join(super::super::META_FILE),
            serde_json::json!({"status": "succeeded"}).to_string(),
        )
        .unwrap();
        let trashed = trash_root(&home).join("job_dup");
        std::fs::create_dir_all(&trashed).unwrap();
        std::fs::write(trashed.join(DELETED_AT_FILE), "2026-01-01T00:00:00+00:00").unwrap();

        assert_eq!(delete_job_core(&home, "job_dup"), Err(DeleteJobError::TrashOccupied));
        assert!(live.is_dir(), "被拒时原目录必须原封不动");
        assert_eq!(
            std::fs::read_to_string(trashed.join(DELETED_AT_FILE)).unwrap(),
            "2026-01-01T00:00:00+00:00",
            "回收站里那一份也不许被盖掉"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 失败分类是**分开的**：进行中 / 找不到 / meta 损坏，三者不能合并成一类
    /// （CLI 与 HTTP 都照这个分类映射退出码与状态码——合并了，两条入口就都会把
    /// "先取消再删"和"你敲错了 id"说成同一句话）。
    #[test]
    fn delete_job_core_keeps_in_progress_and_not_found_apart() {
        let home = fresh_home("delete-classify");
        let running = home.join("history").join("job_running");
        std::fs::create_dir_all(&running).unwrap();
        std::fs::write(
            running.join(super::super::META_FILE),
            serde_json::json!({"status": "running"}).to_string(),
        )
        .unwrap();

        assert_eq!(delete_job_core(&home, "job_running"), Err(DeleteJobError::InProgress));
        assert_eq!(delete_job_core(&home, "job_absent"), Err(DeleteJobError::NotFound));
        assert!(running.is_dir(), "进行中的记录拒绝后不许被动过");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 路径穿越在这个新入口上同样被挡住（`restore` 单独走 `safe_job_id`，`delete` 走
    /// `open_job` → `resolve_job_dir`）——两条都必须回 NotFound，而不是去碰 history 外面的目录。
    #[test]
    fn cores_reject_traversal_ids() {
        let home = fresh_home("traversal");
        for id in ["../outside", "a/b", "..", ""] {
            assert_eq!(delete_job_core(&home, id), Err(DeleteJobError::NotFound), "id={id:?}");
            assert_eq!(restore_job_core(&home, id), Err(RestoreJobError::NotFound), "id={id:?}");
        }
        assert!(!home.join("outside").exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}
