//! 同步组：workspace 的存储与并发控制（docs/runner/04「串行化：每 workspace 一把锁，
//! 先于一切」）。已实现 `workspace-init`/`manifest/version`/`manifest`/`changeset`/`reserve`/
//! `full` 六个端点——`git-*` 是后续批次。

pub mod changeset;
pub mod fsmeta;
pub mod full;
pub mod manifest;
pub mod pods_cache;
pub mod workspace_meta;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use tokio::sync::Mutex;

// `Entry` 没有跟着一起在这里重导出：目前没有调用点需要越过 `manifest::Entry` 直接引用它
// （`api/sync.rs` 用的是 `Manifest` 这个顶层类型）。`Reservation` 则相反——`api/sync.rs`
// 的 `reserve` handler 要直接构造它写入 `WorkspaceMeta.reservation`，所以在这批（`reserve`
// 端点实现）跟着导出。
pub use manifest::Manifest;
pub use workspace_meta::{Reservation, SyncMode, SyncSummary, WorkspaceMeta};

/// 暂存/备份槽位腾不出来时的失败。**必须带上是哪个路径**——2026-09-04 生产上用户拿到的
/// 是 `✕ 同步被拒绝: INTERNAL: 内部错误`：不说路径、不说该怎么办、也不说这事永远不会自己好。
#[derive(Debug)]
pub struct ScratchBlocked {
    /// 腾不出来的槽位（绝对路径，runner 侧的 workspace 内路径）。
    pub path: String,
    /// 底层原因（含 errno 文案）。
    pub reason: String,
}

impl std::fmt::Display for ScratchBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "暂存目录 {} 无法清空也无法挪走：{}", self.path, self.reason)
    }
}

impl std::error::Error for ScratchBlocked {}

/// 把 `<stem>.stale-*` 这类"上一次挪走留下的残留"尽力删掉（失败忽略——它们本来就是因为
/// 删不掉才被挪走的，能删掉说明属主问题已经解决，此时这里就是回收磁盘的唯一出口）。
fn sweep_rotated_scratch(parent: &std::path::Path, stem: &str) {
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        if name.starts_with(&format!("{stem}.stale-")) {
            let path = entry.path();
            if let Err(err) = std::fs::remove_dir_all(&path) {
                // 不静默：这条是"磁盘还在涨"的唯一线索（属主问题没修就会一直走到这里）。
                tracing::warn!(path = %path.display(), error = %err, "轮换出来的暂存残留删不掉，需要人工处理（构建容器属主见 [run].user）");
            }
        }
    }
}

/// 腾出一个暂存/备份槽位（`.incoming` / `.old` / `.staging`），**删不动就整棵挪走**。
///
/// 【为什么需要它】这三处原来都写成 `let _ = std::fs::remove_dir_all(&dir);`，看起来"有自愈"，
/// 实际只覆盖了"残留可删"那一半。2026-09-04 生产实测（`forge-ci-smoke` / `wst_316128a15ee7`，
/// runner-linux-1 与 runner-linux-3 各一份）暴露了另一半：smoke 工程没声明 `[run].user` ⇒ 构建容器以
/// root 跑 ⇒ 在 `src/` 里写出 root 属主文件 ⇒ 换下来的 `.old/` **uid 1000 的 runner 删不动**
/// ⇒ `let _ =` 把这个失败整个吞掉 ⇒ 紧接着 `rename(src, .old)` 的的目标是一个**非空目录**
/// ⇒ Linux `rename(2)` 返回 **ENOTEMPTY(39)**（macOS 同一个错误号是 66）⇒ sync 被拒 →
/// job 永远进不了 `ready` → 60s 租约到点 `LEASE_EXPIRED`，**而且每次重试撞同一块石头**。
///
/// 【为什么"挪走"是有效且合法的】`rename` 一个目录只需要**父目录**的写权限，完全不需要动它
/// 里面的内容——所以"内容全是别人属主、删不掉"的目录，恰好是**挪得走**的。槽位于是重新可用，
/// 同步继续，而那块有问题的树**原样留在盘上**供人排查（不是被"修好"顺手擦掉——人工/自动删除
/// 的作用在本项目历史上恰恰是把证据抹掉、让同一个缺陷重新长回来）。
///
/// 返回值：`Ok(Some(挪去的路径))` = 原来删不掉、已整棵挪走；`Ok(None)` = 槽位本来就是空的或
/// 已删干净；`Err(ScratchBlocked)` = 连挪都挪不动（例如父目录不可写），此时**只能失败**，
/// 但带上路径与原因。
pub(crate) fn clear_or_rotate_scratch(dir: &std::path::Path) -> std::result::Result<Option<std::path::PathBuf>, ScratchBlocked> {
    if !dir.exists() {
        return Ok(None);
    }
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(None),
        Err(remove_err) => {
            let Some(stem) = dir.file_name().and_then(std::ffi::OsStr::to_str).map(str::to_string) else {
                return Err(ScratchBlocked { path: dir.display().to_string(), reason: format!("删不掉且目录名无法解析: {remove_err}") });
            };
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let rotated = dir.with_file_name(format!("{stem}.stale-{stamp}"));
            match std::fs::rename(dir, &rotated) {
                Ok(()) => {
                    tracing::warn!(
                        from = %dir.display(), to = %rotated.display(), error = %remove_err,
                        "暂存槽位删不掉（多半是构建容器写出的异属主内容），已整棵挪走以免同步被永久卡死"
                    );
                    // 顺手回收更早的轮换残留：属主问题解决后磁盘就能自动收敛，不必人工清理。
                    if let Some(parent) = dir.parent() {
                        sweep_rotated_scratch(parent, &stem);
                    }
                    Ok(Some(rotated))
                }
                Err(rename_err) => Err(ScratchBlocked {
                    path: dir.display().to_string(),
                    reason: format!("删不掉（{remove_err}），挪走也失败（{rename_err}）"),
                }),
            }
        }
    }
}


#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WsKey {
    pub project_id: String,
    pub project: String,
    /// 决策 C：工作目录分片 id（capability 携带）。None 时退化为 project 分片（单分片）。
    pub workspace_tag: Option<String>,
}

/// 一个 `(device_id, project)` 的 workspace。字段拆两层是故意的（docs/runner/04）：
/// `sync_lock` 串行化"互相之间"（changeset/full/git-base/回收谁先到谁先做），
/// `build_locked` 是"拒绝而非等待"的标志（构建期间同步请求直接 409，不排队）。
pub struct Workspace {
    /// `{workspace_root}/ws/{project_id}/{project}/{workspace_tag}`——不含 `src/` 那一层。
    /// workspace_tag 为 None 时退化为 project 分片（与 manager 的 workspacePath 逐段一致）。
    pub dir: PathBuf,
    pub sync_lock: Mutex<()>,
    /// 领活循环置位/复位（`docs/runner/02:206-207`「`assigned`/`running` 都算」）——
    /// 写者是 `Workspace::lock_for_build` 返回的 `BuildLockGuard`（见下方），检查点在
    /// 同步入口（`api/sync.rs::check_not_locked_or_reserved`）。**不要绕开 guard 直接
    /// `.store()` 这个字段**——`exec/mod.rs::run_one` 有多个提前 return 分支，手写清理
    /// 容易漏，RAII 才能保证 panic/task abort 也一定清干净。
    pub build_locked: AtomicBool,
}

impl Workspace {
    pub fn src_dir(&self) -> PathBuf {
        self.dir.join("src")
    }

    pub async fn load_manifest(&self) -> Result<Manifest> {
        Manifest::load(&self.dir).await
    }

    pub async fn load_meta(&self) -> Result<WorkspaceMeta> {
        WorkspaceMeta::load(&self.dir).await
    }

    /// 领活循环在"job 交给 run_one 处理的第一时间"调用（早于 ensure_image_present/
    /// run_container——`docs/runner/02:206-207` 把 `assigned` 也算进 `build_locked` 生效
    /// 的范围，不是只有容器真正起来之后才算）。`self: &Arc<Self>`——guard 需要独立持有
    /// 一份 `Arc<Workspace>` clone，跟调用方各自的生命周期解耦，这样即使调用方那份引用
    /// 因为函数提前 return 而失效，guard 自己持有的这份仍然有效、Drop 时能正确访问
    /// `build_locked`。
    ///
    /// 【revert-then-confirm-fail 已验证】reviewer 复现过的真实缺口：`build_locked` 定义了、
    /// `check_not_locked_or_reserved` 检查了，但整个 crate 里从来没有任何地方置位——真实构建
    /// 跑着的时候推一次 changeset，得到 `200` 而不是 `409 WORKSPACE_LOCKED`，源码树被并发
    /// 改写没有任何拒绝。这个方法 + `BuildLockGuard` 是这条链路唯一的写者。
    pub fn lock_for_build(self: &Arc<Self>) -> BuildLockGuard {
        self.build_locked.store(true, Ordering::Relaxed);
        BuildLockGuard { workspace: self.clone() }
    }
}

/// `Workspace::lock_for_build` 返回的 RAII guard——建模自本 crate 已有的 `api/git.rs:102`
/// `let _ws_guard = ws.sync_lock.lock().await;` 模式。`exec/mod.rs::run_one` 有好几个
/// 提前 return 的分支（image build 失败、cancel 命中、running 状态上报收到 stale 等），
/// 手动在每个分支分别清理容易漏掉某一处，而且不能覆盖 panic/task abort（tokio
/// `JoinHandle::abort()` 会在下一个 await 点丢弃这个 future，future 里持有的局部变量
/// 照样按 Rust 的析构顺序被 drop，这正是这里选 guard 而不是手写清理代码的原因）。
pub struct BuildLockGuard {
    workspace: Arc<Workspace>,
}

impl Drop for BuildLockGuard {
    fn drop(&mut self) {
        self.workspace.build_locked.store(false, Ordering::Relaxed);
    }
}

pub struct WorkspaceStore {
    workspace_root: PathBuf,
    /// workspace 属主（2026-08-28 生产缺陷修复）：`reconcile_reservations` /
    /// `release_reservation_for_job` 重写 workspace.json 时按它 chown。心跳对账是
    /// 同步服务之外的第三个 workspace.json 写入方，不能只覆盖 HTTP/Iroh 两条同步路径。
    owner: crate::ownership::WorkspaceOwner,
    map: Mutex<HashMap<WsKey, Arc<Workspace>>>,
}

impl WorkspaceStore {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root, owner: crate::ownership::WorkspaceOwner::default(), map: Mutex::new(HashMap::new()) }
    }

    /// 链式设置 workspace 属主（main.rs 从 runner.toml 接入；测试默认 noop，不必每个
    /// 测试都传一遍——`new` 保持原签名也是这个原因）。
    pub fn with_owner(mut self, owner: crate::ownership::WorkspaceOwner) -> Self {
        self.owner = owner;
        self
    }

    /// runner 本地 workspace 根目录；Pods 内容缓存以它为父目录，但位于 `ws/` 之外。
    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    pub fn owner(&self) -> crate::ownership::WorkspaceOwner {
        self.owner
    }

    /// 目录布局：`{workspace_root}/ws/{project_id}/{project}/{workspace_tag}`（docs/runner/01）。
    /// workspace_tag 为 None 时退化为 project 分片——与 manager 的 workspacePath 逐段一致
    /// （两端不一致会导致 `docker run -w` 指向错误目录，见 workspace-path.ts 头那段「漏了 /src」教训）。
    pub fn dir_for(&self, key: &WsKey) -> PathBuf {
        let tag = key.workspace_tag.as_deref().unwrap_or(&key.project);
        self.workspace_root
            .join("ws")
            .join(&key.project_id)
            .join(&key.project)
            .join(tag)
    }

    /// 拿到（或首次创建）某个 workspace 的句柄。**不做磁盘 IO**——目录是否真的存在
    /// 由调用方按语义决定（`workspace-init` 会显式建目录；其它端点缺目录时表现为
    /// `NO_WORKSPACE`，不该在这里静默 mkdir）。返回的 `Arc<Workspace>` 在进程生命周期内
    /// 对同一个 key 保持同一个实例，这样 `sync_lock` 才能真正起到串行化作用——每次都新建
    /// 一把锁等于没有锁。
    pub async fn get_or_create(&self, key: WsKey) -> Arc<Workspace> {
        let mut map = self.map.lock().await;
        if let Some(ws) = map.get(&key) {
            return ws.clone();
        }
        let dir = self.dir_for(&key);
        let ws = Arc::new(Workspace { dir, sync_lock: Mutex::new(()), build_locked: AtomicBool::new(false) });
        map.insert(key, ws.clone());
        ws
    }

    /// docs/runner/02「续期：随心跳对账，不设独立 endpoint」——**这是 reservation 清除/续期
    /// 的主路径**，`Reservation::is_expired`（本地 TTL）只是兜底层。全量同步模型
    /// （docs/runner/02:194-195）：`active` 是"当前仍然有效的全集"，不是增量——`reservation_id`
    /// 出现在里面的刷新 `expires_at_ms`；workspace 上有 `Some(reservation)` 但其
    /// `reservation_id` 不在 `active` 里的，直接清除，不需要"主动通知释放"和"没被提到"两种
    /// 情况的区分（同一条协议原文）。
    ///
    /// 【已知的覆盖缺口，如实记录，不假装覆盖了全部——后果是双向的，只讲其中一个方向会
    /// 让人误以为过期检查全方位兜底了】这里只遍历 `map` 里**进程启动以来被 `get_or_create`
    /// 触碰过**的 workspace——`WorkspaceStore` 目前没有"启动时扫描磁盘、恢复全部已知
    /// workspace"的能力（那是更大的启动恢复批次的事，跟 main.rs 里孤儿容器扫描那条 TODO
    /// 是同一类"还没做"，不是这个方法的 bug）。runner 重启后，一个带着有效 reservation、
    /// 但重启后还没被任何请求碰过的 workspace，不会被这条心跳对账刷新到，此时：
    ///
    /// - **释放方向（该释放但没释放）**：job 已经终态/被取消，reservation 本该被清掉，
    ///   但对账够不到它——`expires_at_ms` 最坏 30 分钟后自动失效，是**保护性**的兜底，
    ///   跟"必现死锁"那次的性质一样，只是被这条覆盖缺口重新绕开了心跳这条快速通道。
    /// - **续期方向（该续期但没续期）——risk，不是 protection**：job 还在真实构建中，
    ///   reservation 本该继续有效，但对账同样够不到它——`expires_at_ms` 到 30 分钟时会
    ///   把这个仍然有效、仍在被使用的预留当成过期，允许另一个 job 抢占同一个 workspace。
    ///   **这不是兜底保护，是重新打开了 reservation 机制本来要防的那个洞**（docs/design/03
    ///   「不变量 2·版本预留」原话："已经 ready 的那份源码被悄悄改掉，构建出来的东西对不上
    ///   任何一次提交"）。
    ///
    /// 这条风险不是这批（心跳对账）新引入的——`RESERVATION_TTL_MS = 30 分钟`本身就是
    /// 整个 reservation 设计从一开始就接受的系统性上限（"reservation 陈旧到什么程度算
    /// 可以被抢占"），这批做的是**缩小**这个窗口在正常路径下的发生概率（有心跳对账时，
    /// 正常情况根本走不到 30 分钟这条线），不是消除它。触发续期方向这条风险需要好几个
    /// 低概率事件叠加（runner 重启 + 构建超过 30 分钟 + 期间没有任何请求碰这个 workspace +
    /// 同时有第二个 job 抢占同一 workspace）——消除它的路径是"启动时扫描磁盘恢复全部已知
    /// workspace"，属于更大的启动恢复批次，见 `TODO.md`。
    ///
    /// 【为什么每个 workspace 的读改写要经过 `sync_lock`，而不是像文件头注释最初设想的那样
    /// 跳过它】仔细分析后发现跳过反而有一个真实的丢失更新风险：`reserve` 创建新预留和这里
    /// 的"清除"都会写 `workspace.json`，如果不互斥，可能出现"`reserve` 刚创建的预留还没被
    /// 这一轮心跳的 `active` 列表看见（网络往返的先后顺序问题），这一轮对账就把它当成
    /// '不在列表里' 误清掉"。加锁本身不能消除这类时序问题（`active` 列表内容本身就可能是
    /// 那一刻的快照），但能防止更基础的"两处同时写、后写的覆盖前写的却没读到前写的内容"这类
    /// 数据损坏。且实践中不会造成心跳新鲜度下降：**一个真的有 reservation 的 workspace，
    /// 不会有其它长时间持有 `sync_lock` 的操作在跑**——changeset/full/git-base 在有效
    /// reservation 期间会被 `check_not_locked_or_reserved` 直接 409 拒绝，不会进来跟这里
    /// 抢锁；唯一可能短暂持锁的是 `reserve` 自己创建预留的那一小段（一次网络往返 + 一次文件
    /// 写），远小于 10 秒的心跳周期。
    pub async fn reconcile_reservations(&self, active: &[(String, i64)]) {
        let active_by_id: HashMap<&str, i64> = active.iter().map(|(id, expires_at_ms)| (id.as_str(), *expires_at_ms)).collect();

        let workspaces: Vec<Arc<Workspace>> = {
            let map = self.map.lock().await;
            map.values().cloned().collect()
        };

        for ws in workspaces {
            let Ok(_guard) = ws.sync_lock.try_lock() else {
                tracing::debug!(
                    dir = %ws.dir.display(),
                    "心跳对账：workspace sync_lock 正被同步或回收操作占用，跳过本轮对账（避免阻塞 10s 心跳周期，下轮心跳重试）"
                );
                continue;
            };
            let mut meta = match ws.load_meta().await {
                Ok(m) => m,
                Err(err) => {
                    tracing::warn!(error = %err, dir = %ws.dir.display(), "心跳对账：读 workspace.json 失败，跳过本次");
                    continue;
                }
            };
            let Some(current) = meta.reservation.clone() else {
                continue; // 没有 reservation，这个 workspace 跟本次对账无关。
            };

            match active_by_id.get(current.reservation_id.as_str()) {
                Some(&new_expires_at_ms) => {
                    if current.expires_at_ms == new_expires_at_ms {
                        continue; // 没变化，不做无意义的写盘。
                    }
                    meta.reservation = Some(Reservation { expires_at_ms: new_expires_at_ms, ..current });
                    if let Err(err) = meta.store(&ws.dir, &self.owner).await {
                        tracing::warn!(error = %err, dir = %ws.dir.display(), "心跳对账：续期写盘失败");
                    }
                }
                None => {
                    meta.reservation = None;
                    match meta.store(&ws.dir, &self.owner).await {
                        Ok(()) => tracing::info!(
                            reservation_id = current.reservation_id,
                            dir = %ws.dir.display(),
                            "心跳对账：manager 不再持有该 reservation，已清除"
                        ),
                        Err(err) => tracing::warn!(error = %err, dir = %ws.dir.display(), "心跳对账：清除预留写盘失败"),
                    }
                }
            }
        }
    }

    /// 某个 job 的结果已经被 manager 确认收下之后，**立刻**清掉它占着的 workspace 预留。
    ///
    /// 【为什么需要这条快速通道，心跳对账不够】清预留原本只有心跳对账一条路径（10 秒一轮），
    /// 而 manager 一收到终态结果就会**立即**把同一个 (device,project) 排队中的下一个 job
    /// 提升成 leased。于是出现一个稳定的时间差：客户端拿到"你可以开始了"的答复，马上来同步，
    /// runner 这边上一个 job 的预留却还没到下一轮心跳、还挂在 `workspace.json` 上——
    /// 同步被 `409 WORKSPACE_RESERVED` 拒掉，这个构建**直接失败**，不是重试、不是排队。
    ///
    /// 窗口就是心跳周期，最长 10 秒；而"上一个构建刚结束、下一个紧接着被放行"恰恰必然
    /// 落在这个窗口里——所以这不是偶发竞态，是排队场景下的高频必现路径。#38 打满实测：
    /// 一轮 6 个构建里 3 个走到"排队后被提升"，其中 2 个撞上 409 直接失败，剩下 1 个只是
    /// 恰好有一轮心跳插在中间才幸免。
    ///
    /// 【为什么在这个时机清是安全的】调用点在 `report_result_until_accepted` 返回之后——
    /// 那一刻 manager 已经明确收下终态（或永久拒绝），这个 reservation 在 manager 眼里
    /// 必然已经不在 `activeReservations` 里了。也就是说这里做的事，跟下一轮心跳对账**结论
    /// 完全一致**，只是早了最多一个心跳周期，不引入任何新语义。
    ///
    /// 【为什么按 job_id 匹配而不是 reservation_id】调用点手里稳定持有的是 job_id；
    /// `Reservation` 本身带 `job_id` 字段，按它匹配可以避免把 job_id→reservation_id 的
    /// 映射再传一手。更重要的是**只清自己那一条**：若这个 workspace 上的预留已经属于别的
    /// job（极端时序下上一个预留早被清掉、新 job 已经重新预留），job_id 对不上就不动它——
    /// 绝不能顺手清掉别人正在用的预留。
    /// 在调用方已持有 `ws.sync_lock` 的前提下，检查并清除属于 `job_id` 的 workspace 预留。
    ///
    /// 返回 `true` 表示已经找到 `job_id` 对应的预留并完成清除尝试（调用方可提前结束遍历，
    /// 因为一个 job 只可能占一个 workspace）；返回 `false` 表示该 workspace 不是目标 job。
    async fn try_clear_reservation_locked(
        &self,
        ws: &Workspace,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        job_id: &str,
    ) -> bool {
        let mut meta = match ws.load_meta().await {
            Ok(m) => m,
            Err(err) => {
                tracing::warn!(error = %err, dir = %ws.dir.display(), "结束即释放：读 workspace.json 失败，跳过");
                return false;
            }
        };
        let Some(current) = meta.reservation.clone() else {
            return false;
        };
        if current.job_id != job_id {
            return false; // 是别人的预留，不能碰
        }

        meta.reservation = None;
        match meta.store(&ws.dir, &self.owner).await {
            Ok(()) => tracing::info!(
                job_id,
                reservation_id = current.reservation_id,
                dir = %ws.dir.display(),
                "结束即释放：job 终态已被 manager 收下，立即清除该 job 的 workspace 预留"
            ),
            Err(err) => tracing::warn!(
                job_id,
                error = %err,
                dir = %ws.dir.display(),
                "结束即释放：清除预留写盘失败（不致命，下一轮心跳对账会兜底）"
            ),
        }
        true
    }

    pub async fn release_reservation_for_job(&self, job_id: &str) {
        /// 仅在第一轮 `try_lock()` 未命中任何 workspace 时，才对锁争用项做短时有界等待，
        /// 既避免偶发与心跳对账 / reserve 撞锁 1ms 漏清导致下一排队 job 409，
        /// 又防止长期被同步或回收锁住的 workspace 阻塞释放路径。
        const CONTENDED_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

        let workspaces: Vec<Arc<Workspace>> = {
            let map = self.map.lock().await;
            map.values().cloned().collect()
        };

        let mut contended: Vec<Arc<Workspace>> = Vec::new();
        for ws in workspaces {
            let Ok(guard) = ws.sync_lock.try_lock() else {
                contended.push(ws);
                continue;
            };
            if self.try_clear_reservation_locked(&ws, &guard, job_id).await {
                return;
            }
        }

        for ws in contended {
            let Ok(guard) = tokio::time::timeout(CONTENDED_LOCK_WAIT, ws.sync_lock.lock()).await else {
                tracing::debug!(
                    job_id,
                    dir = %ws.dir.display(),
                    wait_ms = CONTENDED_LOCK_WAIT.as_millis() as u64,
                    "结束即释放：workspace sync_lock 持续被占用，跳过该 workspace（若属本 job，下轮心跳对账会兜底清除）"
                );
                continue;
            };
            if self.try_clear_reservation_locked(&ws, &guard, job_id).await {
                return;
            }
        }
    }

    /// 【#95】启动时扫描磁盘，把 `ws/{project_id}/{project}/{workspace_tag}` 下已经存在的 workspace
    /// 都恢复进内存 map——让心跳对账（`reconcile_reservations`）不再只覆盖"进程启动以来被
    /// `get_or_create` 触碰过"的 workspace。只做内存恢复（`get_or_create` 本身不碰磁盘），
    /// 不落盘、不校验 workspace 内容。恢复之后，一个带有效 reservation、但重启后还没被任何
    /// 请求碰过的 workspace 也能被心跳对账续期/清除，补上"续期方向"那个覆盖缺口。
    pub async fn scan_existing_workspaces(&self) {
        let ws_root = self.workspace_root.join("ws");
        let mut projects = match tokio::fs::read_dir(&ws_root).await {
            Ok(d) => d,
            Err(_) => return, // ws/ 不存在：全新环境，没有可恢复的 workspace。
        };
        while let Some(project_dir) = projects.next_entry().await.ok().flatten() {
            if !project_dir.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Some(project_id) = project_dir.file_name().to_str().map(|s| s.to_string()) else { continue };
            let mut names = match tokio::fs::read_dir(project_dir.path()).await {
                Ok(p) => p,
                Err(_) => continue, // 读某个 project 目录失败：跳过，不影响其它。
            };
            while let Some(name_dir) = names.next_entry().await.ok().flatten() {
                if !name_dir.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let Some(project) = name_dir.file_name().to_str().map(|s| s.to_string()) else { continue };
                let mut tags = match tokio::fs::read_dir(name_dir.path()).await {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                while let Some(tag_dir) = tags.next_entry().await.ok().flatten() {
                    if !tag_dir.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let Some(tag) = tag_dir.file_name().to_str().map(|s| s.to_string()) else { continue };
                    self.get_or_create(WsKey {
                        project_id: project_id.clone(),
                        project: project.clone(),
                        workspace_tag: Some(tag),
                    })
                    .await;
                }
            }
        }
    }
}

/// project 名不像 device_id 那样有协议层的字符集约束（`schema/CreateBuildRequest.json`
/// 的 `project` 只要求 `minLength: 1`，没有 pattern）——它直接来自 URL 路径段，且会被
/// 原样拼进文件系统路径（`ws/{device_id}/{project}/src`）。design/02「路径拼装即隔离」
/// 的论证只覆盖了 device_id 那一层（来自已校验的 token），project 这一层协议本身没有
/// 兜底，**这里必须自己挡住路径穿越**（`..`、绝对路径开头、内嵌 `/`）——否则一个恶意或
/// 打错的 project 名能让 workspace 目录逃出 `ws/{device_id}/` 之外。
pub fn validate_project_name(project: &str) -> Result<(), String> {
    if project.is_empty() {
        return Err("project 不能为空".to_string());
    }
    if project.contains('/') || project.contains('\\') {
        return Err("project 不能包含路径分隔符".to_string());
    }
    if project == "." || project == ".." {
        return Err("project 不能是 . 或 ..".to_string());
    }
    Ok(())
}

/// 冷启动/规则重建：按 `syncRules.exclude` 建 glob 集合。用 `globset`（已经是依赖，
/// `exec/container.rs` 之外这是第二处用它）——跟 client 侧同一套 glob 语义
/// （design/03「三处必须用同一份规则」，这里是 runner 侧的落实）。
pub fn build_exclude_set(patterns: &[String]) -> Result<globset::GlobSet> {
    let mut builder = globset::GlobSetBuilder::new();
    for p in patterns {
        let glob = globset::Glob::new(p).with_context(|| format!("exclude 模式不合法: {p}"))?;
        builder.add(glob);
    }
    builder.build().context("构建 exclude GlobSet 失败")
}

/// 根据原始 exclude 规则构造**严格等价**的安全目录剪枝 `GlobSet`：
/// - 只要规则列表存在任意以 `!` 开头的否定规则，保守返回 `None`；
/// - 仅纳入以 `/**` 结尾且截掉末尾 `/**` 后非空、不以 `/` 结尾的模式（如 `.git/**`、`**/build/**`）；
/// - 绝不把裸目录规则 `build/` 或 `build` 纳入剪枝集合。
pub fn build_safe_dir_prune_set(patterns: &[String]) -> Option<globset::GlobSet> {
    if patterns.iter().any(|p| p.trim_start().starts_with('!')) {
        return None;
    }
    let mut builder = globset::GlobSetBuilder::new();
    let mut added = 0usize;
    for raw in patterns {
        let Some(prefix) = raw.strip_suffix("/**") else {
            continue;
        };
        if prefix.is_empty() || prefix.ends_with('/') {
            continue;
        }
        if let Ok(glob) = globset::Glob::new(prefix) {
            builder.add(glob);
            added += 1;
        }
    }
    if added == 0 {
        return None;
    }
    builder.build().ok()
}

pub(crate) fn should_prune_dir(
    rel_dir: &str,
    dir_prune: Option<&globset::GlobSet>,
    exclude: &globset::GlobSet,
) -> bool {
    let Some(prune) = dir_prune else {
        return false;
    };
    if !prune.is_match(rel_dir) {
        return false;
    }
    exclude.is_match(format!("{rel_dir}/__forge_prune_probe__"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_project_name_rejects_path_traversal() {
        assert!(validate_project_name("acme-app").is_ok());
        assert!(validate_project_name("../etc").is_err());
        assert!(validate_project_name("a/../../b").is_err());
        assert!(validate_project_name("/etc/passwd").is_err());
        assert!(validate_project_name("..").is_err());
        assert!(validate_project_name("").is_err());
    }

    #[tokio::test]
    async fn get_or_create_returns_the_same_instance_for_the_same_key() {
        let store = WorkspaceStore::new(PathBuf::from("/tmp/forge-runner-test-store"));
        let key = WsKey { project_id: "dev_test0000000000".to_string(), project: "proj".to_string(), workspace_tag: None };

        let a = store.get_or_create(key.clone()).await;
        let b = store.get_or_create(key).await;

        // Arc::ptr_eq 而不是比较内容——要证明的是"同一把锁"，不是"内容相同的两把锁"，
        // 后者起不到串行化的作用（两个 Mutex 各锁各的，等于没锁住同一件事）。
        assert!(Arc::ptr_eq(&a, &b), "同一个 WsKey 应该拿到同一个 Workspace 实例（同一把 sync_lock）");
    }

    /// 【reconcile_reservations 三个方向的测试共用】建一个真实临时 workspace 目录，写入一份
    /// 带指定 reservation 的 `workspace.json`，返回可供后续 reconcile 调用的 `WorkspaceStore`
    /// + 目录路径，供逐条断言磁盘上最终的状态。
    async fn setup_workspace_with_reservation(reservation: Option<Reservation>) -> (WorkspaceStore, PathBuf, WsKey) {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("forge-runner-test-reconcile-{}-{id}", std::process::id()));
        let key = WsKey { project_id: "dev_reconcile00000".to_string(), project: "proj".to_string(), workspace_tag: None };
        let store = WorkspaceStore::new(root);
        let ws = store.get_or_create(key.clone()).await;
        tokio::fs::create_dir_all(&ws.dir).await.unwrap();
        let meta = WorkspaceMeta {
            sync_rules_hash: Some("sha256:test".to_string()),
            exclude: vec![],
            reservation,
            pending_sync_steps: Vec::new(),
            pending_sync_steps_truncated: false,
            ..Default::default()
        };
        meta.store(&ws.dir, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        let dir = ws.dir.clone();
        (store, dir, key)
    }

    #[tokio::test]
    async fn reconcile_reservations_refreshes_expires_at_for_id_still_in_active_list() {
        let (store, dir, _key) = setup_workspace_with_reservation(Some(Reservation {
            reservation_id: "rsv_still_active00".to_string(),
            job_id: "job_x".to_string(),
            manifest_version: 1,
            expires_at_ms: 1_000,
        }))
        .await;

        store.reconcile_reservations(&[("rsv_still_active00".to_string(), 999_999)]).await;

        let meta = WorkspaceMeta::load(&dir).await.unwrap();
        let r = meta.reservation.expect("reservation 应该还在，只是续期了");
        assert_eq!(r.expires_at_ms, 999_999, "expires_at_ms 应该被刷新成心跳带来的新值");
        assert_eq!(r.reservation_id, "rsv_still_active00", "reservationId/jobId 等其它字段不应该被改动");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconcile_reservations_clears_reservation_not_in_active_list() {
        let (store, dir, _key) = setup_workspace_with_reservation(Some(Reservation {
            reservation_id: "rsv_terminated0000".to_string(),
            job_id: "job_y".to_string(),
            manifest_version: 1,
            expires_at_ms: 999_999_999_999,
        }))
        .await;

        // active 列表里完全没提到这个 reservationId——全量语义下，没被提到 == 不再有效。
        store.reconcile_reservations(&[("rsv_someone_else00".to_string(), 1)]).await;

        let meta = WorkspaceMeta::load(&dir).await.unwrap();
        assert!(meta.reservation.is_none(), "不在 active 列表里的 reservation 应该被清除，即使 expires_at_ms 还没到");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconcile_reservations_leaves_workspaces_without_a_reservation_untouched() {
        let (store, dir, _key) = setup_workspace_with_reservation(None).await;

        // 不应该因为 active 列表非空就凭空给一个没有 reservation 的 workspace 编一个——
        // reconcile 只做"有 reservation 时续期/清除"，不做"创建"。
        store.reconcile_reservations(&[("rsv_totally_unrelated".to_string(), 999_999_999_999)]).await;

        let meta = WorkspaceMeta::load(&dir).await.unwrap();
        assert!(meta.reservation.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【#38 回归】job 终态被 manager 收下之后必须**立刻**能清掉预留，不能只等心跳对账。
    /// 不修的话：manager 一收终态就把排队中的下一个 job 提升成 leased 放客户端过来同步，
    /// 而这里的预留要等下一轮心跳（10s）才清，客户端稳定撞 409 WORKSPACE_RESERVED 直接
    /// 构建失败。实测 6 个构建打满时，3 个"排队后被提升"里有 2 个因此失败。
    #[tokio::test]
    async fn release_reservation_for_job_clears_this_jobs_reservation_immediately() {
        let (store, dir, _key) = setup_workspace_with_reservation(Some(Reservation {
            reservation_id: "rsv_just_finished0".to_string(),
            job_id: "job_done".to_string(),
            manifest_version: 7,
            // 故意给一个远未到期的时间：证明清除靠的是"这个 job 结束了"，
            // 不是靠 expires_at_ms 过期兜底。
            expires_at_ms: 999_999_999_999,
        }))
        .await;

        store.release_reservation_for_job("job_done").await;

        let meta = WorkspaceMeta::load(&dir).await.unwrap();
        assert!(meta.reservation.is_none(), "job 已终态，它占的预留应该被立即清除，不必等心跳对账");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 安全性：只能清自己那一条。极端时序下上一条预留可能已经被清、新 job 已经重新预留同一个
    /// workspace——这时若按"反正是这个 workspace"顺手清掉，等于把别人正在用的预留掀了，
    /// 直接违反"版本预留"不变量（ready 的源码被悄悄改掉）。
    #[tokio::test]
    async fn release_reservation_for_job_never_touches_another_jobs_reservation() {
        let (store, dir, _key) = setup_workspace_with_reservation(Some(Reservation {
            reservation_id: "rsv_someone_elses0".to_string(),
            job_id: "job_other".to_string(),
            manifest_version: 9,
            expires_at_ms: 999_999_999_999,
        }))
        .await;

        store.release_reservation_for_job("job_done").await;

        let meta = WorkspaceMeta::load(&dir).await.unwrap();
        let r = meta.reservation.expect("别人的预留必须原样保留");
        assert_eq!(r.reservation_id, "rsv_someone_elses0");
        assert_eq!(r.job_id, "job_other");
        assert_eq!(r.manifest_version, 9, "其它字段也不应被改动");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【reviewer 查出的真实缺口，修复点】`build_locked` 的唯一写者。不涉磁盘 IO——
    /// `get_or_create` 本身就是纯内存操作，直接断言 `AtomicBool` 的值就够了，不需要
    /// 走真实 HTTP；真实 HTTP 端到端的版本见 `api/sync.rs` 里对应的回归测试。
    #[tokio::test]
    async fn lock_for_build_sets_the_flag_and_drop_clears_it() {
        let store = WorkspaceStore::new(PathBuf::from("/tmp/forge-runner-test-lock-for-build"));
        let key = WsKey { project_id: "dev_lockforbuild00".to_string(), project: "proj".to_string(), workspace_tag: None };
        let ws = store.get_or_create(key).await;

        assert!(!ws.build_locked.load(Ordering::Relaxed), "初始状态不应该已经锁着");

        {
            let _guard = ws.lock_for_build();
            assert!(ws.build_locked.load(Ordering::Relaxed), "guard 存活期间 build_locked 应该置位");
        }

        assert!(!ws.build_locked.load(Ordering::Relaxed), "guard 离开作用域自动 drop 后应该清除");
    }

    /// 【team-lead 明确要求覆盖的场景：panic/task abort 也要清干净】这正是选 RAII 而不是
    /// 在 `run_one` 每个提前 return 分支手写 `.store(false, ...)` 的理由——手写清理天然
    /// 覆盖不到"整个 task 被外部 abort"这种非正常退出。用 `tokio::spawn` + `JoinHandle::
    /// abort()` 直接验证这条承诺，不是只在注释里断言。
    #[tokio::test]
    async fn lock_for_build_guard_still_clears_when_the_holding_task_is_aborted() {
        let store = WorkspaceStore::new(PathBuf::from("/tmp/forge-runner-test-lock-for-build-abort"));
        let key = WsKey { project_id: "dev_lockforbuild01".to_string(), project: "proj".to_string(), workspace_tag: None };
        let ws = store.get_or_create(key).await;

        let ws_for_task = ws.clone();
        let handle = tokio::spawn(async move {
            let _guard = ws_for_task.lock_for_build();
            // 模拟"构建还在跑"——挂起在一个足够长的 await 点上，好让外部有机会在它自然
            // 结束前 abort 它，而不是巧合地等它自己跑完。
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        });

        // 等 guard 确实已经生效再 abort——否则测试可能在 guard 创建之前就 abort，那样
        // "清除"会因为"从来没置位过"而巧合成立，测不出真正想验证的性质。有限超时包住这个
        // 轮询：如果 lock_for_build 哪天回归（不再置位），这里应该是一个几秒内就能看到的
        // 干净失败，不是让测试在 CI 里挂起——revert-then-confirm-fail 验证时确认过这一点：
        // 回退 `lock_for_build` 的置位那一行，这个轮询会一直等不到条件成立。
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if ws.build_locked.load(Ordering::Relaxed) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("lock_for_build 应该在创建 guard 时就同步置位 build_locked，不应该等 5 秒都等不到");

        handle.abort();
        let _ = handle.await; // 预期是 JoinError::is_cancelled()，这里只关心它已经停止

        assert!(!ws.build_locked.load(Ordering::Relaxed), "task 被 abort 后，guard 的 Drop 仍然应该清掉 build_locked");
    }

    /// 【#95】扫描恢复后，一个"重启后还没被 get_or_create 碰过"的 workspace 也能被
    /// reconcile_reservations 到达——这正是续期方向那个覆盖缺口要补的性质。
    #[tokio::test]
    async fn scan_existing_workspaces_lets_reconcile_reach_a_never_touched_workspace() {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("forge-runner-test-scan-{}-{id}", std::process::id()));
        let store = WorkspaceStore::new(root);

        // 直接建目录 + 写 workspace.json（绕过 get_or_create，模拟"重启后还没被碰过"）。
        let key = WsKey { project_id: "dev_scantest00001".to_string(), project: "proj".to_string(), workspace_tag: None };
        let dir = store.dir_for(&key);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let meta = WorkspaceMeta {
            sync_rules_hash: Some("sha256:test".to_string()),
            exclude: vec![],
            reservation: Some(Reservation {
                reservation_id: "rsv_scantest00001".to_string(),
                job_id: "job_x".to_string(),
                manifest_version: 1,
                expires_at_ms: 999_999_999_999, // 远未过期，靠 reconcile 清，不靠 TTL 兜底
            }),
            pending_sync_steps: Vec::new(),
            pending_sync_steps_truncated: false,
            ..Default::default()
        };
        meta.store(&dir, &crate::ownership::WorkspaceOwner::default()).await.unwrap();

        store.scan_existing_workspaces().await;

        // active 列表为空 → 这个 reservation 不在列表里，应该被清掉。若 scan 没生效、
        // reconcile 够不到它，reservation 会原样残留，测试失败。
        store.reconcile_reservations(&[]).await;

        let loaded = WorkspaceMeta::load(&dir).await.unwrap();
        assert!(loaded.reservation.is_none(), "scan 恢复后 reconcile 应该能到达并清除这个未触碰 workspace 的 reservation");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `clear_or_rotate_scratch` 的两半：**删不动要挪得走**，**连挪都挪不动时必须报错且带上路径**。
    ///
    /// 只测前一半的话，"rename 失败就当作没事继续"（最笨的实现）也能通过——它同样让后续
    /// `rename(src, .old)` 不再撞 ENOTEMPTY，但代价是槽位其实没腾空、切换会在别处炸，
    /// 而且**错误被吞掉这件事本身正是本次要修的病**。所以后一半必须单独钉。
    #[test]
    #[cfg(unix)]
    fn scratch_slot_rotates_when_undeletable_and_reports_when_rotation_also_fails() {
        use std::os::unix::fs::PermissionsExt;
        // 同样靠"去掉写权限"造失败 ⇒ root 下不成立 ⇒ 显式跳过（root 下有效的同型用例在
        // `full::tests::recovers_when_old_slot_is_occupied_by_a_file`）。
        if crate::ownership::current_identity().0 == 0 {
            eprintln!("[SKIP] scratch_slot_rotates_when_undeletable_…：以 uid 0 运行，权限型构造不成立。");
            return;
        }

        // —— ① 删不动 → 整棵挪走，槽位腾空，内容保留 ——
        let dir = std::env::temp_dir().join(format!("forge-runner-test-scratch-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".old/locked/inner")).unwrap();
        std::fs::write(dir.join(".old/locked/inner/x.txt"), b"foreign owner in production").unwrap();
        // 去掉 `locked` 的写权限 ⇒ unlink 它里面的文件必然 EACCES ⇒ remove_dir_all(.old) 失败。
        std::fs::set_permissions(dir.join(".old/locked/inner"), std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(dir.join(".old").exists(), "前置条件：槽位非空");

        let moved = clear_or_rotate_scratch(&dir.join(".old")).expect("删不动时必须能整棵挪走（rename 只需要父目录写权限）");
        assert!(moved.is_some(), "结论：应该返回被挪去的位置");
        assert!(!dir.join(".old").exists(), "槽位必须腾空，否则下一次 rename(src, .old) 还是 ENOTEMPTY");
        let rotated = moved.expect("上面已断言是 Some");
        assert!(rotated.file_name().map(|n| n.to_string_lossy().starts_with(".old.stale-")).unwrap_or(false), "挪走后的命名应是 .old.stale-*，实际 {}", rotated.display());
        assert!(rotated.join("locked/inner/x.txt").exists(), "内容必须整棵保留（挪走 ≠ 销毁——擦了证据下一个人只会重新踩）");

        std::fs::set_permissions(rotated.join("locked/inner"), std::fs::Permissions::from_mode(0o755)).ok();
        let _ = std::fs::remove_dir_all(&dir);

        // —— ② 父目录也不可写 → 挪不动，必须报错且带上是哪个路径 ——
        let dir2 = std::env::temp_dir().join(format!("forge-runner-test-scratch-blocked-{}", std::process::id()));
        let _ = std::fs::set_permissions(&dir2, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(dir2.join(".old/locked/inner")).unwrap();
        std::fs::write(dir2.join(".old/locked/inner/x.txt"), b"x").unwrap();
        std::fs::set_permissions(dir2.join(".old/locked/inner"), std::fs::Permissions::from_mode(0o500)).unwrap();
        // 最后一步才把父目录收紧：此时 remove 与 rename 都会失败。
        std::fs::set_permissions(&dir2, std::fs::Permissions::from_mode(0o500)).unwrap();

        let err = clear_or_rotate_scratch(&dir2.join(".old")).expect_err("连挪都挪不动时必须报错，不能假装成功");
        std::fs::set_permissions(&dir2, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(dir2.join(".old/locked/inner"), std::fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("[原始事实] 两半都失败时的报错 = {err}");
        assert!(err.path.contains(".old"), "报错必须带上是哪个路径，实际 = {}", err.path);
        assert!(err.reason.contains("删不掉") && err.reason.contains("挪走也失败"), "必须说清两道尝试都失败了，实际 = {}", err.reason);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// Bug 2a 回归：某 workspace 长时间持有 `sync_lock`（如大仓库同步/git-base/回收）时，
    /// `reconcile_reservations` 必须 `try_lock` 立即跳过该 workspace 而不阻塞心跳循环，
    /// 且其余未加锁 workspace 仍正常完成续期/清除对账。
    #[tokio::test]
    async fn reconcile_reservations_skips_locked_workspace_without_blocking_and_reconciles_others() {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("forge-runner-test-reconcile-trylock-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = WorkspaceStore::new(root.clone());

        let locked_key = WsKey {
            project_id: "prj_trylock000001".to_string(),
            project: "proj-locked".to_string(),
            workspace_tag: Some("wst_locked".to_string()),
        };
        let free_renew_key = WsKey {
            project_id: "prj_trylock000001".to_string(),
            project: "proj-free-renew".to_string(),
            workspace_tag: Some("wst_free_renew".to_string()),
        };
        let free_clear_key = WsKey {
            project_id: "prj_trylock000001".to_string(),
            project: "proj-free-clear".to_string(),
            workspace_tag: Some("wst_free_clear".to_string()),
        };

        let owner = crate::ownership::WorkspaceOwner::default();
        let ws_locked = store.get_or_create(locked_key).await;
        let ws_free_renew = store.get_or_create(free_renew_key).await;
        let ws_free_clear = store.get_or_create(free_clear_key).await;

        for (ws, rsv_id, expires) in [
            (&ws_locked, "rsv_locked0000001", 1_000_i64),
            (&ws_free_renew, "rsv_free_renew001", 2_000_i64),
            (&ws_free_clear, "rsv_free_clear001", 999_999_i64),
        ] {
            tokio::fs::create_dir_all(&ws.dir).await.unwrap();
            let meta = WorkspaceMeta {
                sync_rules_hash: Some("sha256:test".to_string()),
                exclude: vec![],
                reservation: Some(Reservation {
                    reservation_id: rsv_id.to_string(),
                    job_id: "job_x".to_string(),
                    manifest_version: 1,
                    expires_at_ms: expires,
                }),
                pending_sync_steps: Vec::new(),
                pending_sync_steps_truncated: false,
                ..Default::default()
            };
            meta.store(&ws.dir, &owner).await.unwrap();
        }

        // 模拟大仓库 sync/reclaim 正在持有 ws_locked 的 sync_lock。
        let _held_lock = ws_locked.sync_lock.lock().await;

        let started = std::time::Instant::now();
        store
            .reconcile_reservations(&[("rsv_free_renew001".to_string(), 888_888)])
            .await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "reconcile_reservations 遇锁占用必须立即跳过并在 <200ms 内返回，实际耗时: {elapsed:?}"
        );

        let locked_meta = WorkspaceMeta::load(&ws_locked.dir).await.unwrap();
        assert_eq!(
            locked_meta.reservation.as_ref().map(|r| r.reservation_id.as_str()),
            Some("rsv_locked0000001"),
            "被锁占用的 workspace 应跳过本轮对账，reservation 原样保留"
        );

        let renew_meta = WorkspaceMeta::load(&ws_free_renew.dir).await.unwrap();
        assert_eq!(
            renew_meta.reservation.as_ref().map(|r| r.expires_at_ms),
            Some(888_888),
            "未加锁的 workspace 必须正常续期"
        );

        let clear_meta = WorkspaceMeta::load(&ws_free_clear.dir).await.unwrap();
        assert!(
            clear_meta.reservation.is_none(),
            "未加锁且不在 active 列表中的 workspace 必须正常清除预留"
        );

        drop(_held_lock);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 回归：验证 `release_reservation_for_job` 的两阶段锁策略：
    /// 1. 若目标 workspace 与心跳对账/其它短操作撞锁（例如 50ms），必须短等拿到锁并成功清除，
    ///    不会像纯 `try_lock` 那样漏清导致下一个排队 job 撞 409；
    /// 2. 若无关 workspace 长期被大同步锁住，目标 workspace 未加锁时应在第一轮立即命中返回，
    ///    不被无关 workspace 拖慢；
    /// 3. 若目标 workspace 长期被锁（>200ms），必须在有界时间内返回而不无限卡死槽位。
    #[tokio::test]
    async fn release_reservation_for_job_handles_contended_lock_without_missing_target_or_blocking() {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "forge-runner-test-release-rsv-contended-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = WorkspaceStore::new(root.clone());
        let owner = crate::ownership::WorkspaceOwner::default();

        let ws_short = store
            .get_or_create(WsKey {
                project_id: "prj_rel00000001".to_string(),
                project: "proj-short".to_string(),
                workspace_tag: Some("wst_short".to_string()),
            })
            .await;
        let ws_busy = store
            .get_or_create(WsKey {
                project_id: "prj_rel00000001".to_string(),
                project: "proj-busy".to_string(),
                workspace_tag: Some("wst_busy".to_string()),
            })
            .await;
        let ws_fast = store
            .get_or_create(WsKey {
                project_id: "prj_rel00000001".to_string(),
                project: "proj-fast".to_string(),
                workspace_tag: Some("wst_fast".to_string()),
            })
            .await;

        for (ws, rsv_id, job_id) in [
            (&ws_short, "rsv_short00000001", "job_short_contended"),
            (&ws_busy, "rsv_busy000000001", "job_long_stuck"),
            (&ws_fast, "rsv_fast000000001", "job_fast_hit"),
        ] {
            tokio::fs::create_dir_all(&ws.dir).await.unwrap();
            let meta = WorkspaceMeta {
                sync_rules_hash: Some("sha256:test".to_string()),
                exclude: vec![],
                reservation: Some(Reservation {
                    reservation_id: rsv_id.to_string(),
                    job_id: job_id.to_string(),
                    manifest_version: 1,
                    expires_at_ms: 999_999,
                }),
                pending_sync_steps: Vec::new(),
                pending_sync_steps_truncated: false,
                ..Default::default()
            };
            meta.store(&ws.dir, &owner).await.unwrap();
        }

        // 无关 workspace 长期持锁，持续覆盖后续 3 个场景。
        let _long_busy_guard = ws_busy.sync_lock.lock().await;

        // 场景 1：目标 workspace 未加锁，第一轮 try_lock 直接命中，不应等待长期被锁的 ws_busy。
        let t_fast = std::time::Instant::now();
        store.release_reservation_for_job("job_fast_hit").await;
        assert!(
            t_fast.elapsed() < std::time::Duration::from_millis(100),
            "第一轮已命中目标 workspace 时不应等待无关锁，实际耗时 {:?}",
            t_fast.elapsed()
        );
        assert!(
            WorkspaceMeta::load(&ws_fast.dir).await.unwrap().reservation.is_none(),
            "未加锁目标 workspace 的预留必须立即清除"
        );

        // 场景 2：目标 workspace 短暂持锁 50ms（模拟心跳对账/短操作撞锁），第二轮短等后必须清除，不可漏清。
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let ws_short_bg = ws_short.clone();
        let holder = tokio::spawn(async move {
            let _short_guard = ws_short_bg.sync_lock.lock().await;
            let _ = locked_tx.send(());
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });
        locked_rx.await.unwrap();
        let t_short = std::time::Instant::now();
        store.release_reservation_for_job("job_short_contended").await;
        holder.await.unwrap();
        assert!(
            t_short.elapsed() < std::time::Duration::from_millis(500),
            "短时锁争用应在释放后迅速完成清理，实际耗时 {:?}",
            t_short.elapsed()
        );
        assert!(
            WorkspaceMeta::load(&ws_short.dir).await.unwrap().reservation.is_none(),
            "短时锁争用（50ms）不能漏清目标 job 的预留"
        );

        // 场景 3：目标 workspace 持续持锁超过 200ms 上限，必须有界跳过不卡死。
        let t_stuck = std::time::Instant::now();
        store.release_reservation_for_job("job_long_stuck").await;
        let stuck_elapsed = t_stuck.elapsed();
        assert!(
            stuck_elapsed >= std::time::Duration::from_millis(180)
                && stuck_elapsed < std::time::Duration::from_secs(2),
            "目标长期持锁时应在 200ms 宽限后有界跳过，实际耗时 {stuck_elapsed:?}"
        );
        assert_eq!(
            WorkspaceMeta::load(&ws_busy.dir)
                .await
                .unwrap()
                .reservation
                .as_ref()
                .map(|r| r.job_id.as_str()),
            Some("job_long_stuck"),
            "超时跳过后原预留保持原状，留待心跳对账兜底"
        );

        drop(_long_busy_guard);
        let _ = std::fs::remove_dir_all(&root);
    }
}
