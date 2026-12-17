//! 串起 `register`（注册 watch）→ 原始事件 → `debounce`（归并/去抖）→ stat → 更新
//! `sync::manifest::LocalManifest`。这是这一片唯一"三块拼在一起才有意义"的地方，
//! `register.rs`/`debounce.rs` 各自独立可测，这里额外测的是"拼起来之后，真实文件系统
//! 操作产出的结果对不对"。
//!
//! **`Weak` 而不是 `Arc`，避免引用环**：notify 的 `EventHandler` 闭包活在 `RecommendedWatcher`
//! 内部，而 `WatchEngine` 把 `RecommendedWatcher` 存在 `Arc<Mutex<Option<...>>>` 里
//! （给注册任务动态补注册新目录用）——如果闭包捕获的是这个 `Arc` 的强引用克隆，就会形成
//! 一个自己指向自己的环（`Arc` 内容物里存的东西又持有指回这个 `Arc` 的强引用）：
//! `WatchEngine` 被 drop 之后，引用计数永远降不到零，watcher（连同它的操作系统级 watch、
//! 内部线程）永远不会真正释放——这是内存/资源泄漏，不会在功能测试里显形（"监听还工作"
//! 看起来没问题），只有专门去查"这个进程还剩几个 watch/线程"才会发现。改用 `Weak`：
//! 升级（`.upgrade()`）成功才操作，`WatchEngine` 才是唯一的强引用持有者，drop 之后环被
//! 打破。
//!
//! **【真实踩到的坑，`.watch()` 不能在 notify 回调里同步调用】**第一版设计里，"发现新建
//! 目录 → 立刻在 `EventHandler` 回调内部调用 `watcher.watch(...)` 补注册"这条路径会**死
//! 锁**：notify 的 FSEvents（macOS）后端在往回调分发事件的时候持有它自己的内部锁，
//! 而 `Watcher::watch()` 需要拿的正是这同一把锁——在回调里同步调 `.watch()` 就是在等一把
//! 自己已经（间接）持有的锁，永远等不到。真实调试过程：写了几层 `eprintln!` 逐步定位，
//! 一路确认"事件收到了"→"确实是目录"→"`Weak::upgrade()` 成功"→"`Mutex::lock()` 成功"→
//! "`guard` 里确实有 watcher"，卡在紧接着那一行 `watch_new_directory_subtree(...)`
//! 调用本身——它连一行日志都没打印出来，说明卡在了它内部的 `.watch()` 调用上，不是之前
//! 任何一步的逻辑错误。**修法**：把"要不要补注册"的判断（便宜、安全）留在回调里，但真正
//! 的 `.watch()` 调用挪到一个独立的 async 任务（`new_dir_rx` 消费者）——回调只管往一个
//! 单独的 `mpsc` channel 里丢一个路径，不直接摸 `watcher_holder` 的锁。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use notify::RecommendedWatcher;
use tokio::sync::mpsc;

use super::debounce::{self, RawEvent};
use super::register;
use crate::config::ProjectSyncConfig;
use crate::sync::full_tar::forward_slash_path;
use crate::sync::manifest::{LocalEntry, LocalManifest};
use crate::sync::mode::{self, GitIndex};

/// `registration_task` 里 `spawn_blocking` 闭包的返回值——`.watch()` 调用本身要
/// 100~140ms（实测），不能直接放进 async task（会占住一个 tokio worker 线程整段时间），
/// 挪进 `spawn_blocking` 之后，"升级 `Weak` 失败"（该退出任务）和"`watcher_holder` 里
/// 还没存东西"（该跳过这一条、继续等下一条）这两种原本在 async 块里直接 `break`/
/// `continue` 的情况，需要一个返回值把结果带出 `spawn_blocking`，在外层 async 代码里
/// 再决定 `break`/`continue`——`spawn_blocking` 的闭包边界不能直接控制外层循环。
enum RegistrationStep {
    /// `Weak::upgrade()` 失败——`WatchEngine` 已经被 drop，外层循环该 `break`。
    EngineGone,
    /// `watcher_holder` 里的 `Option` 还是 `None`（启动过程中的极短窗口）——外层循环该
    /// `continue`，不是致命遗漏（初始状态由 `build_local()` 的全量扫描兜底）。
    WatcherNotYetStored,
    Done(Result<register::RegisterResult>),
}

pub struct WatchEngine {
    watcher_holder: Arc<StdMutex<Option<RecommendedWatcher>>>,
    /// 当前 manifest 状态——跟 `sync::manifest::build_local()` 产出的是同一个类型，
    /// 不是另起一套结构；下游（changeset/reserve）不需要区分"这份 manifest 是全量扫描
    /// 出来的还是增量维护出来的"。
    pub manifest: Arc<StdMutex<LocalManifest>>,
    /// 【2026-09-08 从 `Arc<AtomicBool>` 换成一对 epoch 计数器，止血生产漏传缺陷】旧版本
    /// 只是一个"脏"标志，`store(false)` 一清就当作"已恢复可信"——但清除和"新的失效"之间
    /// 存在竞态：如果清除发生在一次全量重扫**期间**又有新目录 Create（该重扫的快照已经
    /// 不完整），`store(false)` 会把这次实际上仍然不可信的状态错误地标记成可信，重演
    /// "看起来已恢复、实际仍漏"的同一类问题。换成"失效发生了几次"（`manifest_
    /// invalidation_epoch`）和"最后一次成功对账时是第几次"（`reconciled_manifest_epoch`）
    /// 两个独立计数器：只有当一次全量重扫**前后** `manifest_invalidation_epoch` 都没有
    /// 变化，才能把 `reconciled_manifest_epoch` 推进到那个值——由消费方（`sync_now`）
    /// 负责这个"稳定对账"判断，这里只负责维护"失效发生过几次"这个事实。
    pub manifest_invalidation_epoch: Arc<AtomicU64>,
    /// 见 `manifest_invalidation_epoch` 的文档——只有消费方完成一次"稳定"（前后 epoch
    /// 不变）的全量重扫之后才会推进这个值。`needs_full_rescan()` 拿两者比较。
    pub reconciled_manifest_epoch: Arc<AtomicU64>,
    /// 【deploy-runner 真实环境复测发现，这次接的降级】目录数超过平台安全上限
    /// （`register::check_macos_watch_count_limit`/`check_inotify_watch_limit`）时，
    /// `start()` 不再硬失败——降级成"不注册任何 OS 级 watch，但 `manifest` 仍然是一次
    /// 真实全量扫描的结果"。这个字段就是"降级发生过"这件事的显式标记，构造之后不会再
    /// 变（不是 `AtomicBool`：降级与否在 `start()` 这一次调用里就定了，不需要跨任务的
    /// 可见性更新机制）。**调用方必须自己判断这个降级能不能接受**——`WatchEngine` 不知道
    /// 也不该知道"这个工程是不是可用的 git 仓库"这种上层语义，那是 `daemon::server::
    /// ensure_watch` 的职责（见其文档注释）。
    pub watch_disabled: bool,
    /// 建立这个 engine 时采用的同步配置快照（`ProjectSyncConfig` 原始结构，不是派生出来的
    /// `GlobSet`）。调用方（`daemon::server::ensure_watch` / `sync_now`）拿**当前**配置跟这份
    /// 快照比，不同就停旧 engine、按新配置重启——将来往 `ProjectSyncConfig` 加字段会自动
    /// 进入比较（`PartialEq`），不依赖谁记得把新字段也塞进某个 hash 函数（§㊽：把它变成会响
    /// 的东西，而不是"记得下次注意"）。只存 exclude 派生出的 hash 会漏掉同一根因的下一个
    /// 实例（watcher 持有过期配置），这就是"配置快照泛化"要做的事。
    pub sync_config: ProjectSyncConfig,
    debounce_task: tokio::task::JoinHandle<()>,
    /// 【见模块文档"`.watch()` 不能在 notify 回调里同步调用"】新建目录的动态补注册在这个
    /// 独立任务里做，不在 notify 的 `EventHandler` 回调里做——避免死锁。
    registration_task: tokio::task::JoinHandle<()>,
}

impl WatchEngine {
    /// 【reviewer 指出，已修】代表这个 `WatchEngine` 实例身份的稳定指针——调用方（比如
    /// `daemon::server` 判断"两次 ensure-watch 是不是复用了同一个实例，不是悄悄起了第二个
    /// 把旧的挤成孤儿"）应该用这个方法，**不该自己摸 `manifest` 字段拿它的 `Arc::as_ptr()`
    /// 当身份代理**——那样耦合了"`manifest` 恰好是个公开 `Arc` 字段"这个实现细节，以后
    /// `WatchEngine` 内部换一种实现（比如 `manifest` 不再是 `Arc` 而是别的），调用方那条
    /// 判断会跟着遭殃，还不一定报错，可能悄悄失效。这个方法本身也是取 `manifest` 这个
    /// `Arc` 的地址——跟直接摸字段在**这一刻**产出同一个值，区别在于这是一个显式声明过
    /// "这是我的稳定身份"的公开接口，`WatchEngine` 内部随便换字段实现都不会破坏它，
    /// 调用方不需要知道也不应该关心指针具体是从哪个内部字段派生出来的。
    pub fn instance_ptr(&self) -> *const () {
        Arc::as_ptr(&self.manifest) as *const ()
    }

    /// `manifest_invalidation_epoch`/`reconciled_manifest_epoch` 不相等 ⇒ 有过一次尚未
    /// 通过"稳定全量重扫"对账的失效——`sync_now` 必须先取一份 fresh snapshot，不能直接
    /// 信这份 `manifest` 快照（见两个字段各自的文档）。
    pub fn needs_full_rescan(&self) -> bool {
        self.manifest_invalidation_epoch.load(Ordering::SeqCst) != self.reconciled_manifest_epoch.load(Ordering::SeqCst)
    }

    /// 当前的 `manifest_invalidation_epoch` 值——调用方（`sync_now`）在开始一次全量重扫
    /// **之前**读一次，重扫完成后把这个值传给 `reconcile_if_stable`，用来判断"重扫期间
    /// 有没有发生新的失效"。
    pub fn current_invalidation_epoch(&self) -> u64 {
        self.manifest_invalidation_epoch.load(Ordering::SeqCst)
    }

    /// 全量重扫**前后**都必须围着同一个 `epoch_before` 调用这个方法才有意义——只有当
    /// `manifest_invalidation_epoch` 从重扫开始到现在**没有变化**（"稳定"）时，才会把
    /// `reconciled_manifest_epoch` 推进到 `epoch_before`，返回 `true`：这次重扫的快照
    /// 可以被当作可信状态使用（写回 cached manifest）。返回 `false` 时**不改动任何状态**
    /// ——调用方不能把这次扫描当作可信快照发出去，也不能把它写回 cache（扫描期间又有
    /// 新目录 Create，这份快照可能已经不完整），必须让 `sync_now` 这一次调用失败、要求
    /// 用户重试，而不是自动重试或用一个越来越大的超时去赌"这次总该扫完了"。
    ///
    /// 【为什么不是简单的 `store(false)`】旧实现用 `AtomicBool` + `store(false)` 清除脏
    /// 标志——如果清除发生在重扫**期间**又有新失效，这个 `store` 会把仍然不可信的状态
    /// 错误标记成可信，重演"看起来已恢复、实际仍漏"的竞态。这里用"重扫前后的值有没有
    /// 变化"代替"清除时是不是干净的"，从根子上排除了这类竞态——不需要额外加锁，两次
    /// `load`（一次在调用方的 `current_invalidation_epoch`，一次在这里）之间即使有新的
    /// `invalidate_manifest` 发生，也只会让这次判定更保守（返回 `false`），不会更宽松。
    pub fn reconcile_if_stable(&self, epoch_before: u64) -> bool {
        if self.manifest_invalidation_epoch.load(Ordering::SeqCst) == epoch_before {
            self.reconciled_manifest_epoch.store(epoch_before, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// docs「daemon 启动（含崩溃后重启）首次必然全量扫描建 manifest」——这里内部调用
    /// `sync::manifest::build_local()`，不要求调用方自己先扫一遍再传进来：启动即扫描是
    /// 这个引擎生命周期的一部分,不是一个容易被调用方忘记的前置步骤。
    ///
    /// **【真实踩到的坑，必须 `canonicalize`】**macOS 上 `/var`（因而 `std::env::temp_dir()`
    /// 返回的 `/var/folders/...`）是指向 `/private/var` 的符号链接——FSEvents（notify 的
    /// macOS 后端）上报的事件路径永远是解析过符号链接之后的真实路径（`/private/var/
    /// folders/...`）。如果 `project_root` 不做 `canonicalize()`，后面每一次
    /// `event_path.strip_prefix(project_root)`（`apply_batch`、动态目录补注册）都会因为
    /// 前缀对不上而**静默失败**（`let Ok(rel) = ... else { continue }`——错误处理本身没
    /// 问题，问题是从来没人告诉你它一直在悄悄丢弃事件）：第一版实现在这台机器上跑真实
    /// 文件系统测试时，所有测试全部超时，一开始怀疑是 notify 没收到事件，写了个独立最小
    /// 复现程序（`notify::recommended_watcher` + `mpsc::channel` + 真实 `fs::write`）直接
    /// 打印收到的事件，才看到事件路径带着 `/private` 前缀、跟传进去的 watch 路径不一致
    /// ——这不是这台机器独有的怪癖，是 macOS 的常规行为，任何在 `/var`/`/tmp` 下开发或者
    /// 工程路径途经其它符号链接的场景都会撞上，`canonicalize()` 是唯一让"watch 用的路径"
    /// 和"事件上报的路径"始终在同一套基准上比较的办法。
    ///
    /// **【deploy-runner 真实环境复测发现，已修】目录数超过平台安全上限时降级，不硬失败**：
    /// 之前 `register::register_watches` 返回 `Err` 时这里直接 `?` 传播、整个 `start()`
    /// 失败——真实撞到 acme_android 这种 4312 个目录的工程时，`ensure-watch` 会硬拒绝，
    /// 连带把依赖它的 `sync_now` 也挡死，即使这个工程走的是完全不依赖 watcher 的 git 基线
    /// 路径（`daemon::server::sync_now`，`gitlocal::status` 的未提交差异检测只问
    /// `git status`）。现在只对 `register::WatchCountLimitExceeded`（downcast 出来，见其
    /// 文档注释）这一种**已知、可以安全降级**的失败特殊处理：不注册任何 watch，
    /// `watch_disabled = true`，但函数正常返回 `Ok`——`initial_manifest`（这一行上面已经
    /// 全量扫描算好）照常可用，"降级之后这个引擎能不能被接受"是调用方的判断，不是这里的。
    /// 其它任何原因的失败（真正的 IO 错误、notify 内部错误）不在这条降级路径里，照常
    /// 硬失败传播出去。
    pub async fn start(project_root: PathBuf, sync_config: ProjectSyncConfig) -> Result<Self> {
        let project_root = project_root.canonicalize().with_context(|| format!("规范化路径失败: {}", project_root.display()))?;
        // 【配置快照泛化】收的是 `ProjectSyncConfig` 结构本身，不是调用方预先派生好的 `GlobSet`
        // ——exclude 的 glob 派生是 engine 自己的事（见字段 `sync_config` 的注释：调用方要拿
        // 当前配置跟这份快照比，所以这里必须同时存下快照，不能只存派生结果）。`build_exclude_
        // globset` 内置了 `.forge/` 运行期子目录与根级 cache 的强制排除（见 config/project.rs），
        // 与调用方在 sync-now 里派生的是同一份语义。
        let exclude = sync_config.build_exclude_globset().context("解析 exclude 规则失败")?;
        let initial_manifest = crate::sync::manifest::build_local_with_materialization(
            &project_root,
            &exclude,
            sync_config.max_materialized_bytes,
        )
        .context("初始全量扫描失败")?;

        let (raw_tx, raw_rx) = mpsc::channel::<RawEvent>(4096);
        let (new_dir_tx, mut new_dir_rx) = mpsc::channel::<PathBuf>(256);
        let watcher_holder: Arc<StdMutex<Option<RecommendedWatcher>>> = Arc::new(StdMutex::new(None));
        let manifest_invalidation_epoch = Arc::new(AtomicU64::new(0));
        let reconciled_manifest_epoch = Arc::new(AtomicU64::new(0));

        let handler = build_event_handler(new_dir_tx, raw_tx.clone(), manifest_invalidation_epoch.clone());

        let mut watcher = notify::recommended_watcher(handler).context("创建 notify watcher 失败")?;
        let (watched_dirs, watch_disabled) = match register::register_watches(&mut watcher, &project_root, &exclude) {
            Ok(dirs) => (dirs, false),
            Err(err) => match err.downcast::<register::WatchCountLimitExceeded>() {
                Ok(limit_err) => {
                    tracing::warn!(
                        project_root = %project_root.display(),
                        reason = %limit_err.message,
                        "watch 注册因超过平台安全上限而降级：不会注册任何后台文件监听（watch \
                         disabled），manifest 已经通过全量扫描算好——调用方需要自己判断这种\
                         降级是否可以接受（见 daemon::server::ensure_watch）"
                    );
                    (Vec::new(), true)
                }
                Err(original_err) => return Err(original_err).context("初始注册 watch 失败"),
            },
        };
        *watcher_holder.lock().expect("watcher_holder 锁中毒") = Some(watcher);

        // 【见模块文档】新建目录的动态补注册——独立任务，不在 notify 回调里做，避免死锁。
        // 只持有 `Weak`：这个任务不应该是 `watcher_holder` 的强引用持有者之一（`WatchEngine`
        // 才是），`new_dir_rx.recv()` 返回 `None`（sender 端，即下面 `handler` 里的
        // `new_dir_tx`，随 watcher 一起被 drop）就是这个任务该退出的信号。
        let watcher_weak_for_registration = Arc::downgrade(&watcher_holder);
        let project_root_for_registration = project_root.clone();
        let exclude_for_registration = exclude.clone();
        let raw_tx_for_registration = raw_tx.clone();
        // 【真实死锁，Phase 3 层②接入时才暴露】`raw_tx`（这个函数一开始 `mpsc::channel()`
        // 拿到的原始发送端）在这里之后不会再被用到——事件分发用的是上面两次 `.clone()`
        // 出来的副本（`handler` 内部那份、`raw_tx_for_registration` 这份）。但如果不显式
        // `drop` 掉，它会作为 `start()` 这个函数自己栈帧里的一个存活局部变量，一直活到
        // `start()` 返回为止。`debounce_task`（下面）靠"所有 `raw_tx` 克隆都被 drop、
        // `raw_rx` 探测到发送端全部消失"来知道该退出；`stop()` 会 `.await` 这个任务真正
        // 退出。之前 `stop()` 只在 `start()` 早已返回之后才被外部（测试）调用，那时候这份
        // 局部变量早随栈帧一起没了，从未暴露过这个问题——这次 Phase 3 层②第一次让
        // `start()` 自己在返回之前调用 `stop()`（哨兵验证失败时），这份还活着的局部变量
        // 就变成了一个真死锁：`start()` 等 `stop()`，`stop()` 等 `debounce_task`，
        // `debounce_task` 等 `raw_tx` 全部 drop，而这份 `raw_tx` 要等 `start()` 返回才会
        // drop——四者循环等待，谁都走不到。显式 `drop` 掉，不依赖"函数迟早会返回"这个
        // 在这条新路径上不再成立的假设。
        drop(raw_tx);
        let invalidation_epoch_for_registration = manifest_invalidation_epoch.clone();
        let registration_task = tokio::spawn(async move {
            while let Some(new_dir) = new_dir_rx.recv().await {
                // 【team-lead 要求，正确性写法，不是这次两个 bug 的延伸】实测过
                // `watcher.watch(...)` 单次调用要 100~140ms——这是一次真正的同步阻塞调用
                // （FSEvents/CoreServices 的开销），不该直接放在 async task 里执行：会占住
                // 一个 tokio async worker 线程整整 100ms+ 不放，这正是压力测试里观察到
                // "debounce_task 在单线程 runtime 下几乎拿不到调度机会"这个现象的根子——
                // 不管有没有大批量新建目录的场景，"async 任务里塞一个 100ms+ 的同步阻塞
                // 调用"本身就不是 tokio 的正确用法。用 `spawn_blocking` 把这一段挪到
                // 阻塞线程池执行，不占用 async worker 线程。
                let watcher_weak = watcher_weak_for_registration.clone();
                let project_root_for_blocking = project_root_for_registration.clone();
                let exclude_for_blocking = exclude_for_registration.clone();
                let dir_for_blocking = new_dir.clone();
                let step = tokio::task::spawn_blocking(move || {
                    let Some(watcher_holder) = watcher_weak.upgrade() else { return RegistrationStep::EngineGone };
                    let mut guard = watcher_holder.lock().expect("watcher_holder 锁中毒");
                    match guard.as_mut() {
                        Some(watcher) => RegistrationStep::Done(register::watch_new_directory_subtree(watcher, &project_root_for_blocking, &dir_for_blocking, &exclude_for_blocking)),
                        None => RegistrationStep::WatcherNotYetStored,
                    }
                })
                .await
                .expect("spawn_blocking 任务不应该 panic（内部没有会 panic 的逻辑）");

                match step {
                    // `watcher_weak` 升级失败——`WatchEngine` 已经被 drop，这个任务该退出了，
                    // 跟原来"直接在 async 块里 upgrade 失败就 break"是同一个语义，只是
                    // upgrade 这一步现在发生在 `spawn_blocking` 内部。
                    RegistrationStep::EngineGone => break,
                    // 启动过程中一个极短的窗口——`.watch()` 可能在 `*watcher_holder.lock()
                    // = Some(watcher)` 真正赋值之前就已经产生事件（`register_watches` 自己
                    // 注册 watch 的过程就可能触发事件），这种情况下这一条新目录信号跳过，
                    // 不是致命遗漏：真正的初始状态由 `build_local()` 的全量扫描兜底。
                    RegistrationStep::WatcherNotYetStored => continue,
                    RegistrationStep::Done(Ok(result)) => {
                        // 补注册期间发现的、已经存在的文件——它们从来没有机会产生"我被
                        // 创建了"这条事件（watch 是补注册之后才生效的），这里手动喂进
                        // 归并 channel，不然会被永久漏掉，不是"晚一点被发现"。
                        for rel in result.files {
                            let _ = raw_tx_for_registration.send(RawEvent { path: project_root_for_registration.join(&rel) }).await;
                        }
                    }
                    // 【reviewer 发现，已修】`strip_prefix(project_root)` 失败（`register.
                    // rs` 现在对这种情况返回 `Err`，不再是静默的 `Ok(false)`）——`canonicalize()`
                    // 处理的是"启动时路径就对不上"，但如果运行过程中 `project_root` 途经的
                    // 符号链接被改指向别处（工程目录被移动是最现实的触发方式），之后所有
                    // 事件都会撞上这种情况。不能静默跳过：这个新目录可能因此永远没有被
                    // 注册 watch，遵循模块"宁可多扫不能漏"的原则，标记需要全量重扫。
                    // 【生产漏传缺陷止血方案第⑤层，2026-09-08】补注册失败是需要关注的信号，
                    // 带上目录路径 + 错误原文（不含 token/body——`register::
                    // watch_new_directory_subtree` 的错误类型本身就不携带这类敏感信息，
                    // 这里只是明确不去拓宽它可能携带的字段）。
                    RegistrationStep::Done(Err(err)) => {
                        tracing::warn!(dir = %new_dir.display(), error = %err, "新建目录补注册失败，已标记本地 manifest 不可信");
                        invalidate_manifest(&invalidation_epoch_for_registration);
                    }
                }
            }
        });

        let manifest = Arc::new(StdMutex::new(initial_manifest));

        let manifest_for_task = manifest.clone();
        let project_root_for_task = project_root.clone();
        let exclude_for_debounce = exclude.clone();
        let max_materialized_bytes_for_debounce = sync_config.max_materialized_bytes;
        let invalidation_epoch_for_task = manifest_invalidation_epoch.clone();
        let debounce_task = tokio::spawn(async move {
            debounce::run(raw_rx, debounce::DEFAULT_QUIET_PERIOD, move |batch| {
                apply_batch_with_materialization(
                    &project_root_for_task,
                    &batch,
                    &mut manifest_for_task.lock().expect("manifest 锁中毒"),
                    &exclude_for_debounce,
                    max_materialized_bytes_for_debounce,
                    &invalidation_epoch_for_task,
                );
            })
            .await;
        });

        let engine = Self {
            watcher_holder,
            manifest,
            manifest_invalidation_epoch,
            reconciled_manifest_epoch,
            watch_disabled,
            sync_config,
            debounce_task,
            registration_task,
        };

        // 【Phase 3 层②：哨兵兜底验证】层①（`register::check_macos_watch_count_limit`/
        // `check_inotify_watch_limit`，在 `register_watches` 内部生效）拦住的是"已知阈值"
        // 这一种失效原因，但阈值数字是这台机器这个 notify 版本实测出来的，换一个系统
        // 版本/notify 版本可能漂移——层①挡不住"实际失效阈值比预设的更低"或者"完全是另一个
        // 原因导致的静默失效"。这一层不关心"为什么会失效"，只验证"结果对不对"：真的创建
        // 几个哨兵文件，限时确认它们真的被收进 manifest，收不到就拒绝启动——不是返回一个
        // 看起来在运行、实际收不到事件的引擎（跟层①一样选"检测到问题就明确拒绝"，不是
        // 启动成功但打一个"可能不可靠"的标志：那个决定依赖的"构建前 stat 校验"闸门这一片
        // 还没实现，见 `apply_batch` 里 `Err(_) =>` 分支的注释）。**`watch_disabled` 时
        // 不需要额外跳过这一步**：`watched_dirs` 此时是空的（降级发生在任何一个真实
        // `.watch()` 调用之前），`pick_canary_dirs` 对空列表直接返回空，`verify_
        // registration_with_canaries` 因此自然是 `Ok(())`——没有已注册的目录，没有什么
        // 好验证的，这是既有代码路径的自然传播，不是这次专门加的特殊分支。
        if let Err(err) = verify_registration_with_canaries(&engine.manifest, &project_root, &watched_dirs).await {
            engine.stop().await;
            return Err(err);
        }

        Ok(engine)
    }

    /// 停止监听——丢掉 watcher（触发 notify 内部线程退出、`EventHandler` 闭包被 drop、
    /// 两个 channel 的最后一个 sender 消失），再等归并/补注册两个任务真正跑完退出。测试
    /// 用它做"确保后续不会再有事件处理"的干净收尾，不是生产必需（`WatchEngine` 被 drop
    /// 时 watcher 也会被 drop，效果类似，只是没有"等任务真正退出"这一步）。
    pub async fn stop(self) {
        self.watcher_holder.lock().expect("watcher_holder 锁中毒").take();
        let _ = self.debounce_task.await;
        let _ = self.registration_task.await;
    }
}

/// 挑哨兵目录——只挑首、尾两个（`watched_dirs` 就是 `register_watches` 真正注册成功的
/// 目录相对路径列表），不是像 `examples/watch_scale_repro.rs`（一次性调查工具）那样挑 9
/// 个：这里是每次 `ensure-watch` 都要付的真实延迟成本，不是调查用的一次性开销。已实测的
/// 失效模式是全有全无（见 `check_macos_watch_count_limit` 文档注释），任意一个哨兵超时
/// 都足够反映"监听整体失效"这个结论，2 个足够，不需要更密集的采样。
fn pick_canary_dirs(watched_dirs: &[String]) -> Vec<&String> {
    if watched_dirs.is_empty() {
        return Vec::new();
    }
    let mut picks = vec![&watched_dirs[0]];
    let last = &watched_dirs[watched_dirs.len() - 1];
    if !std::ptr::eq(picks[0], last) {
        picks.push(last);
    }
    picks
}

/// 【Phase 3 层②的核心逻辑】真的在 `pick_canary_dirs` 选中的目录下各写一个哨兵文件，
/// 限时轮询 `manifest` 确认它们被收录，最后不管成功失败都清理掉这些哨兵文件——不留
/// 痕迹在用户真实工程目录里。3 秒的超时预留了真实 FSEvents 延迟（实测 200~260ms 量级）
/// 加上 `debounce::DEFAULT_QUIET_PERIOD`（200ms）的余量，跟 `engine.rs` 测试模块里
/// `wait_until` 一贯用的 3 秒是同一个量级，不是随意选的数字。
async fn verify_registration_with_canaries(manifest: &Arc<StdMutex<LocalManifest>>, project_root: &Path, watched_dirs: &[String]) -> Result<()> {
    let canary_dirs = pick_canary_dirs(watched_dirs);
    if canary_dirs.is_empty() {
        // 理论上不会发生——`register_watches` 至少会注册工程根本身（`"."`）——但没有
        // 任何目录可以放哨兵时，没有什么可验证的，不是失败。
        return Ok(());
    }

    let mut canary_paths = Vec::with_capacity(canary_dirs.len());
    for (i, rel) in canary_dirs.iter().enumerate() {
        let dir_abs = if rel.as_str() == "." { project_root.to_path_buf() } else { project_root.join(rel) };
        let canary_path = dir_abs.join(format!(".forge-watch-canary-{}-{i}", std::process::id()));
        if let Err(err) = std::fs::write(&canary_path, b"forge watch canary, safe to delete") {
            // 写不进去（权限问题之类）——这不是"监听坏了"，是别的更根本的问题，如实报错，
            // 不要把它包装成一次"监听验证失败"。已经写成功的那些哨兵先清理掉。
            for p in &canary_paths {
                let _ = std::fs::remove_file(p);
            }
            return Err(err).with_context(|| format!("写入哨兵文件失败: {}", canary_path.display()));
        }
        canary_paths.push(canary_path);
    }

    const CANARY_TIMEOUT: Duration = Duration::from_secs(3);
    let deadline = tokio::time::Instant::now() + CANARY_TIMEOUT;
    let mut missing: Vec<PathBuf> = canary_paths.clone();
    while !missing.is_empty() && tokio::time::Instant::now() < deadline {
        {
            let guard = manifest.lock().expect("manifest 锁中毒");
            missing.retain(|p| match p.strip_prefix(project_root).ok().and_then(|rel| forward_slash_path(rel).ok()) {
                Some(rel) => !guard.entries.contains_key(&rel),
                None => true, // 算不出相对路径，保守当成"还没确认"，不是"已经确认"。
            });
        }
        if !missing.is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // 不管上面等到了还是超时了，哨兵文件本身都不该留在用户真实工程目录里。
    for p in &canary_paths {
        let _ = std::fs::remove_file(p);
    }

    // 【不留 manifest 残留】上面这次磁盘删除会异步产生一次真实 Delete 事件,但那要再等
    // 至少一个 `debounce::DEFAULT_QUIET_PERIOD` 才会被处理——如果 `verify_registration_
    // with_canaries` 就此返回，调用方（`start()`）紧接着就会把 `WatchEngine` 交出去，
    // 这段窗口期内 `manifest` 里会残留哨兵条目，把"引擎刚启动"这个应该是干净的初始状态
    // 弄脏（真实撞到过：`creating_a_file_eventually_appears_in_the_manifest_as_an_upsert`
    // 断言"初始扫描时目录是空的，manifest 应该也是空的”，加上这次哨兵验证之后失败了，
    // 因为哨兵条目还没来得及被异步删除事件清掉）。既然这次验证本身已经确认了这些哨兵
    // 路径存在于 `manifest` 里，直接同步 scrub 掉，不用等异步管线追上来——晚一点真实
    // Delete 事件到达时，`apply_batch` 对一个已经不存在的条目再删一次是幂等的空操作，
    // 不会因为这里先手动清过而出错。
    {
        let mut guard = manifest.lock().expect("manifest 锁中毒");
        for p in &canary_paths {
            if let Some(rel) = p.strip_prefix(project_root).ok().and_then(|rel| forward_slash_path(rel).ok()) {
                guard.entries.remove(&rel);
            }
        }
    }

    if missing.is_empty() {
        return Ok(());
    }
    bail!(
        "文件监听注册后自检失败：{} 个哨兵文件在 {CANARY_TIMEOUT:?} 内没有被监听到（{}）。\n\
         这个工程的监听可能已经静默失效——已知的一种情况是已注册目录数超过平台安全上限但没有\n\
         触发预检查（说明实际失效阈值比预设的更低），也可能是完全不同的原因。为了不在这种情况下\n\
         假装监听正常工作，直接拒绝这次 ensure-watch。",
        missing.len(),
        missing.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    )
}

/// 【见模块文档"`.watch()` 不能在 notify 回调里同步调用"】这个回调只做便宜、安全的事：
/// 判断"这是不是一个新建的、没被排除的目录"（一次 `fs::metadata` stat，不碰 watcher），
/// 把路径丢进 `new_dir_tx` 交给独立任务处理；真正的 `.watch()` 调用不在这里发生。
fn build_event_handler(new_dir_tx: mpsc::Sender<PathBuf>, raw_tx: mpsc::Sender<RawEvent>, manifest_invalidation_epoch: Arc<AtomicU64>) -> impl notify::EventHandler {
    move |res: notify::Result<notify::Event>| match res {
        Ok(event) => {
            for path in &event.paths {
                // 新建目录信号——是不是真的需要 watch（有没有被排除）留给消费这个 channel
                // 的独立任务判断（`register::watch_new_directory_subtree` 内部会检查），
                // 这里只做最便宜的"是不是目录"判断，不重复 exclude 匹配逻辑。
                //
                // 【reviewer 实测复现的真实死锁，已修】这里原来用 `blocking_send`——channel
                // 容量 256，短时间内新建超过 256 个目录（`git checkout` 切分支、`npm
                // install`、解压归档到工程目录，都是真实场景，不是构造出来的极端输入）会
                // 把它填满，`blocking_send` 转为阻塞等待，而这次阻塞发生在 notify 分发线程
                // **仍然持有 FSEvents 内部锁**的时候——`registration_task` 这时候正在等
                // 同一把锁去调 `.watch()`，形成循环等待，是本模块文档顶部那次"回调里不能
                // 调 `.watch()`"死锁的同一根源换了一个触发路径。改成 `try_send`（永远不
                // 阻塞，满了立刻返回 `Err`）从根子上消灭这条阻塞路径——不是把 256 提到
                // 更大的数字（那只是把触发门槛推后，更极端的场景下还会复现，治标不治本）。
                //
                // 🔴 【2026-09-08 生产漏传缺陷的核心修复点】旧版本只在 `try_send` **失败**
                // （channel 满）时才置位失效标志——遗漏了更常见、实测确认存在的那个窗口：
                // 即使 `try_send` **成功**，从"这个新目录被丢进队列"到
                // `registration_task` 真正调用完 `.watch()`（实测过单次调用本身就要
                // 100~140ms，且在真实压力下可以观察到 >10s 的排队延迟）之间，这个目录
                // **完全没有任何 watch 覆盖**——期间在它里面新建的文件，notify 从源头上
                // 就不会产生 Create 事件，不是"晚一点被发现"，是永远不会被发现。所以只要
                // 检测到一个新建目录（不管排队是否成功），就必须无条件先失效一次；排队
                // 失败只是这个更大问题集合里的一个子情形，不再需要单独区分处理——统一交给
                // `sync_now` 消费失效标志时强制重扫来兜底。
                if matches!(event.kind, notify::EventKind::Create(_)) && let Ok(true) = std::fs::metadata(path).map(|m| m.is_dir()) {
                    invalidate_manifest(&manifest_invalidation_epoch);
                    let _ = new_dir_tx.try_send(path.clone());
                }
                let _ = raw_tx.blocking_send(RawEvent { path: path.clone() });
            }
        }
        // 【安全优先，不是只对 MaxFilesWatch 反应】docs 字面提到的信号是
        // `Error::MaxFilesWatch`/inotify overflow，但这里对**任何** notify 错误都置位
        // 失效标志——`notify::ErrorKind` 目前只有几个变体，这次没有精确核对每一种在"是否
        // 意味着可能漏事件"这件事上是否都成立（比如 `WatchNotFound`/`PathNotFound` 语义上
        // 更像是编程错误而不是漏事件），但"错误分类错了、少置了一次该置的标志"的后果是真的
        // 少传文件，"错误分类保守、多置了几次不必要的标志"的后果只是多做一次全量重扫
        // （慢但不错）——两种错误的代价不对称，这里选保守的那边，不是没想清楚就摊手全按
        // 错误处理。
        Err(_err) => {
            invalidate_manifest(&manifest_invalidation_epoch);
        }
    }
}

/// 唯一的"标记 manifest 不可信"入口——所有需要保守失效的地方都调这一个函数，不各自
/// `fetch_add`：语义上等价于"发生了一次可能漏事件的情况"，用统一入口保证以后要加日志/
/// 埋点时只有一个地方要改。**不做"清除"**——清除只能由消费方（`sync_now`）在完成一次
/// "稳定"（重扫前后这个计数器没有再变化）的全量重扫之后推进 `reconciled_manifest_epoch`
/// 来实现，见 `WatchEngine::needs_full_rescan` 的文档。
fn invalidate_manifest(epoch: &AtomicU64) {
    epoch.fetch_add(1, Ordering::SeqCst);
}

fn replace_manifest_with_fresh(
    project_root: &Path,
    manifest: &mut LocalManifest,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
) -> Result<Vec<String>> {
    let fresh = crate::sync::manifest::build_local_with_materialization(
        project_root,
        exclude,
        max_materialized_bytes,
    )?;
    let old_entries: std::collections::BTreeSet<String> = manifest.entries.keys().cloned().collect();
    let new_entries: std::collections::BTreeSet<String> = fresh.entries.keys().cloned().collect();
    let old_dirs = manifest.directories.clone();
    let new_dirs = fresh.directories.clone();
    let mut changed: Vec<String> = old_entries
        .union(&new_entries)
        .filter(|path| manifest.entries.get(*path) != fresh.entries.get(*path))
        .cloned()
        .collect();
    changed.extend(old_dirs.symmetric_difference(&new_dirs).cloned());
    changed.sort();
    changed.dedup();
    *manifest = fresh;
    Ok(changed)
}

/// 归并结果落地：对批次里每个绝对路径 `stat`，存在→写入/更新 manifest 条目（upsert），
/// 不存在→从 manifest 移除（delete）。**用 `symlink_metadata` 而不是 `metadata`**——
/// 跟 `sync::manifest::build_local` 同一条规则，避免用"链接指向的目标"的类型伪装成
/// "这个路径本身"的类型（否则一个指向目录的符号链接会被 `metadata()` 报成目录，
/// 完全看不出它其实是一个符号链接）。
///
/// 🔴 **符号链接现在会被纳入 manifest**（2026-09-07 之前的版本这里直接移除/忽略——
/// docs/design/26 阶段 2 任务 1 改了 `build_local` 的行为之后，这里必须跟着改，否则
/// daemon 增量观察到的状态会跟 `forge run` 每次重新全量 `build_local` 算出来的状态
/// 静默分叉：同一个工程，走 daemon 路径和走一次性 `forge run` 路径会对"这个符号链接
/// 有没有变"给出不同答案）。
///
/// 返回值：真正发生了变化的相对路径列表——`engine.rs` 目前不消费它（`manifest` 直接改
/// 好了），留给下一片接 daemon `sync-now`/`ensure-watch` 时判断"要不要触发一次推送"用，
/// 不是死代码：这次没有调用方读它，但产出它的成本几乎为零，不产出的话下一片还得重新
/// 从"哪些条目变了"这个信息完全丢失的状态倒推。
#[cfg(test)]
pub(crate) fn apply_batch(project_root: &Path, batch: &HashSet<PathBuf>, manifest: &mut LocalManifest, manifest_invalidation_epoch: &AtomicU64) -> Vec<String> {
    let exclude = globset::GlobSetBuilder::new().build().expect("空 exclude 必须合法");
    apply_batch_with_materialization(project_root, batch, manifest, &exclude, crate::config::project::DEFAULT_MAX_MATERIALIZED_BYTES, manifest_invalidation_epoch)
}

fn apply_batch_with_materialization(
    project_root: &Path,
    batch: &HashSet<PathBuf>,
    manifest: &mut LocalManifest,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
    manifest_invalidation_epoch: &AtomicU64,
) -> Vec<String> {
    // 单一 mode 来源（docs/design/34 §3.3 批次 2.5）：watch 与全量扫描必须对同一个路径给出
    // 同一个 mode，否则"增量同步"和"重扫一次"会得到两份不同的 manifest——那正是最难看的一类
    // 分叉（现象是"有时候会重传/有时候不会"，而两边各自看起来都对）。
    //
    // 每个去抖批次读一次 index。**代价是明确的**：一批一次 `git ls-files` 子进程（大仓
    // 几十~上百毫秒）。不做成"watch 会话期间只读一次"是因为那样会话中途的 `git add` 不会被
    // 看见，mode 会一直用旧值——一个静默的错值比一次可观测的额外子进程更糟。
    let index = GitIndex::load(project_root);
    let mut changed = Vec::new();
    for abs_path in batch {
        let Ok(rel) = abs_path.strip_prefix(project_root) else {
            invalidate_manifest(manifest_invalidation_epoch);
            continue;
        };
        let Ok(rel_str) = forward_slash_path(rel) else {
            invalidate_manifest(manifest_invalidation_epoch);
            continue;
        };
        if rel_str.is_empty() {
            continue;
        }

        match std::fs::symlink_metadata(abs_path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if exclude.is_match(&rel_str) {
                    continue;
                }
                let link_target = match std::fs::read_link(abs_path) {
                    Ok(target) => target,
                    Err(err) => {
                        tracing::warn!(path = %abs_path.display(), error = %err, "watch 读取符号链接目标失败，保留旧 manifest 并标记失效");
                        invalidate_manifest(manifest_invalidation_epoch);
                        continue;
                    }
                };
                if !crate::sync::manifest::symlink_target_within_root(rel, &link_target) {
                    match replace_manifest_with_fresh(project_root, manifest, exclude, max_materialized_bytes) {
                        Ok(mut fresh_changed) => changed.append(&mut fresh_changed),
                        Err(err) => {
                            tracing::warn!(path = %abs_path.display(), target = ?link_target, error = %err, "watch 物化外部符号链接失败，保留旧 manifest 并标记失效");
                            invalidate_manifest(manifest_invalidation_epoch);
                        }
                    }
                    continue;
                }
                let Some(link_target) = link_target.to_str().map(str::to_string) else {
                    tracing::warn!(path = %abs_path.display(), "内部符号链接目标包含非 UTF-8 字符，保留旧 manifest 并标记失效");
                    invalidate_manifest(manifest_invalidation_epoch);
                    continue;
                };
                let entry = LocalEntry::Symlink { link_target };
                let unchanged = manifest.entries.get(&rel_str) == Some(&entry);
                manifest.entries.insert(rel_str.clone(), entry);
                manifest.source_paths.remove(&rel_str);
                manifest.source_snapshots.remove(&rel_str);
                if !unchanged {
                    changed.push(rel_str);
                }
            }
            Ok(meta) if meta.is_file() => {
                // 符号链接**身份**失配（index 说 120000、磁盘上却是普通文件）与大小写冲突：
                // watch 都不能把这条路径塞进缓存——那会与全量扫描（那边是明确失败）分叉，
                // 于是"增量同步"和"重扫一次"给出两份不同的 manifest。这里保留旧 manifest
                // 并标记失效，让下一次同步走全量路径、在那边用可操作的错误文案明确拒绝。
                if mode::symlink_materialized_as_file(&rel_str, &index) {
                    tracing::warn!(path = %abs_path.display(), "watch 发现符号链接被检出成普通文件，保留旧 manifest 并标记失效");
                    invalidate_manifest(manifest_invalidation_epoch);
                    continue;
                }
                if !exclude.is_match(&rel_str)
                    && let Some(twin) = index.case_twin(&rel_str)
                    && mode::same_directory_entry(abs_path, &project_root.join(twin))
                {
                    tracing::warn!(path = %abs_path.display(), twin = %twin, "watch 发现大小写冲突的两条路径在本机是同一个文件，保留旧 manifest 并标记失效");
                    invalidate_manifest(manifest_invalidation_epoch);
                    continue;
                }
                let mtime_ms = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
                // 与全量扫描、物化叶子同一个函数——单一 mode 来源。
                let mode = mode::resolve_file_mode(&rel_str, abs_path, &meta, &index) as i64;
                // 内容身份（design/43 §4.2）：watch 增量更新也要算 hash，否则 entry 相等判断
                // 只看 metadata，同 mtime 同长度改内容会被当成 unchanged。
                let content_hash = crate::sync::manifest::hash_file_sha256(abs_path);
                let entry = LocalEntry::File { mtime_ms, size: meta.len(), mode, content_hash };
                let unchanged = manifest.entries.get(&rel_str) == Some(&entry);
                manifest.entries.insert(rel_str.clone(), entry);
                manifest.source_paths.remove(&rel_str);
                manifest.source_snapshots.insert(rel_str.clone(), crate::sync::manifest::source_snapshot(abs_path, &meta));
                if !unchanged {
                    changed.push(rel_str);
                }
            }
            Ok(_) => {}
            Err(_) => {
                let prefix = format!("{rel_str}/");
                let has_materialized_subtree = manifest.external_link_snapshots.contains_key(&rel_str)
                    || manifest.entries.keys().any(|path| path.starts_with(&prefix))
                    || manifest.directories.iter().any(|path| path == &rel_str || path.starts_with(&prefix));
                if has_materialized_subtree {
                    match replace_manifest_with_fresh(project_root, manifest, exclude, max_materialized_bytes) {
                        Ok(mut fresh_changed) => changed.append(&mut fresh_changed),
                        Err(err) => {
                            tracing::warn!(path = %abs_path.display(), error = %err, "watch 删除路径后的有效源码重建失败，保留旧 manifest 并标记失效");
                            invalidate_manifest(manifest_invalidation_epoch);
                        }
                    }
                } else {
                    let removed = manifest.entries.remove(&rel_str).is_some();
                    manifest.source_paths.remove(&rel_str);
                    manifest.source_snapshots.remove(&rel_str);
                    manifest.external_link_snapshots.remove(&rel_str);
                    manifest.directories.remove(&rel_str);
                    if removed {
                        changed.push(rel_str);
                    }
                }
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-watch-engine-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 测试用同步配置——`start` 现在收 `ProjectSyncConfig` 结构（配置快照泛化），所以测试也
    /// 直接构造结构本身，不再绕道先拼一个 `GlobSet`。exclude 的 glob 派生交给
    /// `build_exclude_globset`（它会额外带上 `.forge/` 运行期子目录的内置强制排除；这些测试
    /// 不往该目录写文件，不影响断言）。
    fn sync_config(patterns: &[&str]) -> ProjectSyncConfig {
        ProjectSyncConfig {
            exclude: patterns.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// 【#101】真实文件系统 IO + notify + 200ms 静默期的统一等待预算。`wait_until` 是轮询、
    /// 条件满足即返回，调大超时只影响"真正超时"的失败路径、不拖慢通过路径——所以不给单条
    /// 测试各自贴一个拍脑袋的 `Duration::from_secs(3)`，统一给 10s：套件从几十条涨到两百多条
    /// 后，满并发跑时 `spawn_blocking`/真实 IO 的调度竞争加剧，3s 偶尔不够（见 TODO「watch::engine
    /// 某测试在满并发跑全套测试时偶发超时」）。
    const WAIT_UNTIL_TIMEOUT: Duration = Duration::from_secs(10);

    /// 轮询直到条件成立或超时——**不是盲等一个固定时长**：200ms 静默期 + 真实文件系统
    /// IO 在这台机器上的实际延迟无法精确预测，固定 `sleep` 要么留太多余量拖慢测试，要么
    /// 偶尔因为机器负载产生 flaky；轮询用"条件真的满足了"作为唯一的完成信号。
    async fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) {
        let start = tokio::time::Instant::now();
        loop {
            if condition() {
                return;
            }
            if start.elapsed() > timeout {
                panic!("等待条件满足超时（{timeout:?}）");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// `wait_until` 的非 panic 版本——超时返回 `false` 而不是当场失败，给需要"这一轮不行就
    /// 换下一轮重试"的调用方用（见下面 `files_created_in_a_newly_created_directory_are_picked_up`
    /// 的文档注释：它要的不是"再等久一点"，是"这次没等到就换一个全新的事件源重试"）。
    async fn poll_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        let start = tokio::time::Instant::now();
        loop {
            if condition() {
                return true;
            }
            if start.elapsed() > timeout {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 【真实文件系统 + 真实 notify + 真实 200ms 静默期】不是虚拟时钟——这条测试要验证
    /// 的性质本身就是"真实创建一个文件之后，引擎最终产出的 manifest 状态对不对"，虚拟
    /// 时钟测的是 `debounce::run` 内部的归并逻辑（已经在 `debounce.rs` 里测过），这里测
    /// 的是"notify 事件 → 归并 → stat → manifest"这条完整链路真的接对了。
    #[tokio::test(flavor = "multi_thread")]
    async fn creating_a_file_eventually_appears_in_the_manifest_as_an_upsert() {
        let root = temp_dir("create-file");
        let cfg = sync_config(&[".git/**", "**/build/**"]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        assert!(engine.manifest.lock().unwrap().entries.is_empty(), "初始扫描时目录是空的，manifest 应该也是空的");

        std::fs::write(root.join("hello.txt"), b"hello").unwrap();

        wait_until(|| engine.manifest.lock().unwrap().entries.contains_key("hello.txt"), WAIT_UNTIL_TIMEOUT).await;

        let entry = engine.manifest.lock().unwrap().entries.get("hello.txt").cloned().unwrap();
        match entry {
            LocalEntry::File { size, .. } => assert_eq!(size, 5),
            other => panic!("期望 File 条目: {other:?}"),
        }

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_file_eventually_removes_it_from_the_manifest() {
        let root = temp_dir("delete-file");
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let cfg = sync_config(&[]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        assert!(engine.manifest.lock().unwrap().entries.contains_key("a.txt"), "初始扫描应该已经收录了 a.txt");

        std::fs::remove_file(root.join("a.txt")).unwrap();

        wait_until(|| !engine.manifest.lock().unwrap().entries.contains_key("a.txt"), WAIT_UNTIL_TIMEOUT).await;

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// docs「`sync.exclude` 目录海量事件应该完全不触发任何 watch 回调（不是过滤掉了，
    /// 是从来没收到过）」——这条测试往被排除的目录里连续写一堆文件，然后**主动**写一个
    /// 不被排除的哨兵文件；断言哨兵文件的变化被处理了（证明引擎本身工作正常），同时排除
    /// 目录里的文件从始至终没有出现在 manifest 里（证明它们的事件真的没被处理，不是"处理
    /// 了但结果被过滤掉"——如果注册阶段真的没有对 `build/` 目录建立 watch，这些写入操作
    /// 在这条测试里从物理上就不可能产生任何事件，这条断言就是在验证这件事）。
    #[tokio::test(flavor = "multi_thread")]
    async fn excluded_directory_writes_never_show_up_in_the_manifest() {
        let root = temp_dir("exclude-writes");
        std::fs::create_dir_all(root.join("main/build")).unwrap();
        let cfg = sync_config(&["**/build/**"]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        for i in 0..20 {
            std::fs::write(root.join("main/build").join(format!("noise-{i}.txt")), b"noise").unwrap();
        }
        // 哨兵：一个不被排除的文件，确认引擎本身在正常处理事件（不是"根本没启动/notify
        // 出了别的问题导致什么事件都收不到"这种误判成功）。
        std::fs::write(root.join("sentinel.txt"), b"sentinel").unwrap();

        wait_until(|| engine.manifest.lock().unwrap().entries.contains_key("sentinel.txt"), WAIT_UNTIL_TIMEOUT).await;

        // 再等一个静默期以上的时间，确保排除目录里的写入（如果真的产生了事件）有充分
        // 时间被处理并体现在 manifest 里。
        tokio::time::sleep(debounce::DEFAULT_QUIET_PERIOD * 2).await;

        let leaked: Vec<String> = {
            let manifest = engine.manifest.lock().unwrap();
            manifest.entries.keys().filter(|p| p.starts_with("main/build")).cloned().collect()
        };
        assert!(leaked.is_empty(), "被排除目录里的文件不应该出现在 manifest 里: {leaked:?}");

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 编辑器原子保存（写临时文件再 rename）——用真实的"写临时文件 + rename"序列模拟，
    /// 断言最终 manifest 里只有目标文件的最终内容，且这个过程被归并处理（不直接断言
    /// "只触发了一次归并"，因为真实文件系统事件的具体条数跟平台强相关，断言"最终状态
    /// 正确"比断言"内部归并了几次"更贴合 docs"归并到路径最终状态，不重放事件序列"这条
    /// 设计原则本身）。
    #[tokio::test(flavor = "multi_thread")]
    async fn editor_atomic_save_sequence_settles_to_the_correct_final_content() {
        let root = temp_dir("atomic-save");
        std::fs::write(root.join("doc.txt"), b"original").unwrap();
        let cfg = sync_config(&[]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        // 模拟编辑器：写一个临时文件，再 rename 覆盖目标——真实的 Create + Rename 序列。
        std::fs::write(root.join(".doc.txt.tmp"), b"updated content").unwrap();
        std::fs::rename(root.join(".doc.txt.tmp"), root.join("doc.txt")).unwrap();

        wait_until(
            || matches!(engine.manifest.lock().unwrap().entries.get("doc.txt"), Some(LocalEntry::File { size, .. }) if *size == "updated content".len() as u64),
            WAIT_UNTIL_TIMEOUT,
        )
        .await;

        // 临时文件本身不应该作为一个残留条目留在 manifest 里（rename 之后已经不存在于
        // 这个路径了）。
        assert!(!engine.manifest.lock().unwrap().entries.contains_key(".doc.txt.tmp"));

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 新建目录里的文件也应该被监听到——验证"动态补注册"这条路径真的接上了，不是只有
    /// 启动时就存在的目录能被监听。
    ///
    /// 🔴 【2026-09-08 修 flaky，团队复核实测在满并发跑全套测试时偶发失败】旧版本在
    /// 建目录之后**固定 `sleep(100ms)`** 才写文件，赌这段时间足够引擎完成"动态补注册"
    /// （`WatchEngine::start` 模块文档：新目录的 `watcher.watch(...)` 调用不在 notify
    /// 回调里同步做，而是丢进一个独立任务、`spawn_blocking` 执行——那次调用本身实测就要
    /// **100~140ms**，注释原话）。这不是"等太短、慢一点就好"的普通超时问题：如果补注册
    /// 在写文件那一刻还没完成，`newmodule/src/` 这个路径当时**根本没有任何 watch 覆盖**，
    /// 这次 `New.kt` 的 Create 事件从源头上就不会被 notify 捕获——之后不管 `wait_until`
    /// 等多久都不会等到，因为等待的是一个永远不会发生的事件，不是一个"还没处理完"的事件。
    /// 满并发跑全套测试（600+ 个）时调度延迟远不止 100ms，赌输的概率不再是理论上的。
    ///
    /// 修法：不再赌一次能不能追上那个窗口，改成**有界重试、每次用全新的文件名**——重试是
    /// 因为"这一轮没追上"本身就说明补注册当时没完成，重新建一个目录/文件给了补注册任务
    /// 更多真实运行机会；必须用全新文件名（不是反复重写同一个文件）是因为重写已存在的
    /// 文件在部分平台上会被 notify 底层合并成 Modify 而不是 Create 语义，这条测试要验证
    /// 的正是"全新出现的文件"这个场景，语义不能因为重试而漂移。整体预算仍然是
    /// `WAIT_UNTIL_TIMEOUT`（10s，跟本文件其它测试同一个统一超时），不会让测试单次运行
    /// 明显变慢——多数情况下第一轮就能命中，只有真正撞上调度延迟时才会消耗掉更多预算。
    ///
    /// 🔴 **这条测试的 flaky 历史比这次修的这一版长**——`docs/testing/09-fast-follow-待办.md`
    /// §⑪（2026-08-25）/§㉜（2026-08-26）/§62（2026-09-01）各自独立记录过同一条测试在满
    /// 并发下超时，§62 的诊断是"轮询设计方向对，但余量只有 ~3 倍（3.1s vs 10s）"——那个
    /// 诊断**只看到了问题的一半**：它假设的是"事件会来、只是慢"，据此认为加大余量就该解决；
    /// 这次追出来的根因是写文件之前还有一段**固定 sleep 赌动态补注册的时间窗**，赌输时
    /// 事件从源头上就不会产生（不是"慢"，是"不存在"），任何放大 `wait_until` 的余量都救不了
    /// 这一半——两种失效形态在"测试超时"这个输出上完全同形，是本次能分清全靠没有停在
    /// "调大超时"就收手。
    ///
    /// ⚠️ **已知边界，没有为它加固，仅记录**：用两个完整 `cargo test -p forge-client` 进程
    /// 同时跑、共享同一个 target 目录、互相等编译锁，能把机器拖到正常速度的 ~1/20（一次
    /// 单独运行从 13s 变成 360s），这种量级下即使是这版重试逻辑也复现过一次超时失败。这个
    /// 复现手法不是这次发明的——本地 `/tmp` 下一度留有 2026-09-03 一次独立调查的原始日志
    /// （用的是同一招：两个 `cargo test` 进程抢 target 目录锁），但那是 `/tmp` 下的临时文件，
    /// 不是仓库里的稳定记录，读到这条注释时大概率已经不在了，不要去找。团队 2026-09-08
    /// 复核判断：这种量级的系统级调度停顿下，任何固定预算的超时理论上都可能不够，已经不是
    /// "这条测试等待方式对不对"的问题，不值得为它专门加固——留这行注释是为了不让下一个人
    /// 撞见同一现象时又当成新问题重新查一遍。
    ///
    /// 🔴 **2026-09-08 团队复核又发现一个独立诱因，且两个诱因未做过隔离测试**——修复①
    /// （早期拒绝响应）复核期间，`ab-reviewer` 独立发现同一条测试在**满 `cargo test
    /// --workspace` 并行**下会稳定复现失败，跟修复①新增的 64MiB QUIC 传输测试有关。
    /// **下面把"实际观察到的"和"对它的解释"分开写，后者没有做过剖析，不要当成已确认的
    /// 机制去引用**（这条区分本身是团队 2026-09-08 复核时发现最初这里把两者混写了才补的）：
    ///
    /// - **已观察**：64MiB 候选在满并行 `cargo test --workspace` 下连续 3 次同点失败
    ///   （都是这条测试）；四处 `64 * 1024 * 1024` 改成 `4 * 1024 * 1024` 之后，同样的
    ///   `cargo test --workspace` 稳定 exit=0；该用例单独跑（不跟其它测试抢机器）3 次全绿；
    ///   降到 4MiB 后修复①那批新增测试撤掉生产接线仍精确复现失败（判别力没有被削弱）。
    /// - **未验证的解释**：具体是 CPU、内存、还是 tokio 调度公平性造成了资源争用，**没有
    ///   做过剖析**；"重测试挤占同批次轻测试的调度时间窗"是一个跟上面观察相容的解释，
    ///   不是已证实的机制——不要拿它去推"改成单线程跑就行"或"加大机器配置就能解决"这类
    ///   进一步的结论，那些结论建立在一个没验过的因果上。
    ///
    /// 这次这个 `flavor = "multi_thread"` 的转换（本文件 §74 那批，与 daemon/server.rs
    /// 一起改的）**跟上面那个 64MiB→4MiB 降载解的不是同一件事，且这条转换的机制是有依据
    /// 的**（能直接从代码读出来，不是推测）：`current_thread` 下补注册任务与 debounce
    /// 任务合作式抢占同一线程，跟批次里有没有重测试无关，单机器空闲跑也可能踩上；而
    /// 4MiB 降载解的是上面那个还没剖析清楚的资源竞争，跟 runtime 是 current_thread 还是
    /// multi_thread 无关。团队决定两个改动都保留，不做二选一——**但没有人在"含本条 flavor
    /// 转换、仍是 64MiB 未降载"的版本上单独跑过满并行 `cargo test --workspace`，所以
    /// "flavor 对齐单独是否已经足以消除该 flaky"这个问题目前没有答案**。这是团队主动选择
    /// 不去验（两个改动都已经/即将落地，答案不改变要做的事；4MiB 已证明不损失判别力，
    /// 没有额外收益去保留纯 64MiB 版本单独测），不是"验过了、结论是不需要"——半年后有人
    /// 想砍掉其中一个改动时，这一格是空的，需要重新测才能填。
    #[tokio::test(flavor = "multi_thread")]
    async fn files_created_in_a_newly_created_directory_are_picked_up() {
        let root = temp_dir("new-dir");
        let cfg = sync_config(&["**/build/**"]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        std::fs::create_dir_all(root.join("newmodule/src")).unwrap();

        let deadline = tokio::time::Instant::now() + WAIT_UNTIL_TIMEOUT;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let file_name = format!("New{attempt}.kt");
            let rel = format!("newmodule/src/{file_name}");
            std::fs::write(root.join("newmodule/src").join(&file_name), b"class New").unwrap();

            // 每轮只等一小段——命中就退出重试循环；没命中要么是这一轮补注册确实还没完成
            // （换下一轮，给它更多真实时间），要么是预算已经耗尽（下面真正失败）。
            // 500ms：哪怕补注册在写文件那一刻就已经完成，走完 debounce 的 200ms 静默期 +
            // 归并/stat 的真实处理仍需要一点余量——300ms 太贴近静默期本身，会制造不必要的
            // 重试次数（无害但没必要）。
            if poll_until(|| engine.manifest.lock().unwrap().entries.contains_key(rel.as_str()), Duration::from_millis(500)).await {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("重试 {attempt} 次、预算 {WAIT_UNTIL_TIMEOUT:?} 内，新建目录下的文件创建始终没有被 watch 捕获到——不是等太久的问题，可能是动态补注册本身没有生效");
            }
        }

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `apply_batch` 本身是纯逻辑（给定路径 + 真实磁盘状态 → manifest 变化），不需要走
    /// 完整的 notify+debounce 链路就能测——这条覆盖"stat 失败保守当删除处理"这个具体
    /// 判断。
    #[test]
    fn apply_batch_treats_stat_failure_as_a_conservative_delete() {
        let root = temp_dir("apply-batch-delete");
        let mut manifest = LocalManifest::default();
        manifest.entries.insert("gone.txt".to_string(), LocalEntry::File { mtime_ms: 1, size: 1, mode: 0o644, content_hash: None });

        let batch = HashSet::from([root.join("gone.txt")]); // 磁盘上并不存在这个文件
        let dirty = AtomicU64::new(0);
        let changed = apply_batch(&root, &batch, &mut manifest, &dirty);

        assert!(!manifest.entries.contains_key("gone.txt"));
        assert_eq!(changed, vec!["gone.txt".to_string()]);
        assert_eq!(dirty.load(Ordering::SeqCst), 0, "路径在工程根之下、stat 失败但能正常判断——不该触发全量重扫");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn deleting_an_external_directory_replaces_the_whole_cached_subtree() {
        let root = temp_dir("apply-batch-external-dir-delete");
        let external = temp_dir("apply-batch-external-dir-delete-source");
        std::fs::create_dir_all(external.join("empty")).unwrap();
        std::fs::write(external.join("file.txt"), b"payload").unwrap();
        std::os::unix::fs::symlink(&external, root.join("deps")).unwrap();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let mut manifest = crate::sync::manifest::build_local_with_materialization(&root, &exclude, 1024).unwrap();
        assert!(manifest.entries.contains_key("deps/file.txt"));
        assert!(manifest.directories.contains("deps/empty"));
        assert_eq!(manifest.materialization.external_links.len(), 1);

        std::fs::remove_file(root.join("deps")).unwrap();
        let batch = HashSet::from([root.join("deps")]);
        let dirty = AtomicU64::new(0);
        let changed = apply_batch_with_materialization(&root, &batch, &mut manifest, &exclude, 1024, &dirty);

        assert!(!manifest.entries.keys().any(|path| path == "deps" || path.starts_with("deps/")));
        assert!(!manifest.directories.iter().any(|path| path == "deps" || path.starts_with("deps/")));
        assert!(manifest.materialization.external_links.is_empty());
        assert!(changed.iter().any(|path| path == "deps/file.txt"));
        assert_eq!(dirty.load(Ordering::SeqCst), 0, "删除后 fresh plan 成功替换，不应把已处理的删除标为失效");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// 🔴 【这条测试的语义 2026-09-07 被反转，触发 §㊱：改测试语义的人不能是唯一看过这个
    /// 改动的人，已发给 reviewer 复核】旧版本断言"符号链接不应该作为文件条目留在
    /// manifest 里"——那时 `build_local` 也是同样跳过，两处行为一致；`build_local` 的
    /// 行为已经改了（docs/design/26 阶段 2 任务 1），这里必须跟着改，否则 daemon 增量
    /// 观察到的状态会跟 `forge run` 每次全量 `build_local` 算出来的状态静默分叉。
    #[test]
    fn apply_batch_records_symlinks_with_their_relative_target() {
        let root = temp_dir("apply-batch-symlink");
        std::fs::write(root.join("target.txt"), b"target").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("target.txt", root.join("link.txt")).unwrap();

        let mut manifest = LocalManifest::default();
        let batch = HashSet::from([root.join("link.txt")]);
        let dirty = AtomicU64::new(0);
        let changed = apply_batch(&root, &batch, &mut manifest, &dirty);

        match manifest.entries.get("link.txt") {
            Some(LocalEntry::Symlink { link_target }) => assert_eq!(link_target, "target.txt", "相对目标必须原样保留"),
            other => panic!("link.txt 应该是一个 Symlink 条目: {other:?}"),
        }
        assert_eq!(changed, vec!["link.txt".to_string()]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反证：一个路径原来是符号链接（已经在 manifest 里），后来被换成了普通文件——
    /// 必须被判定为"变化"，不能因为路径没变就以为条目也没变。
    #[test]
    fn apply_batch_detects_a_symlink_replaced_by_a_regular_file_as_a_change() {
        let root = temp_dir("apply-batch-symlink-to-file");
        let mut manifest = LocalManifest::default();
        manifest.entries.insert("p".to_string(), LocalEntry::Symlink { link_target: "old-target".to_string() });
        std::fs::write(root.join("p"), b"now a real file").unwrap();

        let batch = HashSet::from([root.join("p")]);
        let dirty = AtomicU64::new(0);
        let changed = apply_batch(&root, &batch, &mut manifest, &dirty);

        match manifest.entries.get("p") {
            Some(LocalEntry::File { size, .. }) => assert_eq!(*size, "now a real file".len() as u64),
            other => panic!("p 应该变成 File 条目: {other:?}"),
        }
        assert_eq!(changed, vec!["p".to_string()], "类型从 symlink 变成 file 必须被判定为变化");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("测试需要可用的 git");
        assert!(status.success(), "git {args:?} 应该成功");
    }

    /// `git rev-parse <spec>`——给"用 index 手术造出 120000 条目"的用例用。平台无关。
    fn git_rev_parse(dir: &std::path::Path, spec: &str) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", spec]).output().unwrap();
        assert!(out.status.success(), "git rev-parse {spec} 应该成功");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// 本批新增分支其一（docs/design/34 批次 2.5）：index 说这条路径是符号链接（120000），
    /// 而磁盘上是普通文件 ⇒ watch **不得**把它当普通文件塞进缓存（那会与全量扫描——那边是
    /// 明确失败——给出两份不同的 manifest），必须保留旧条目并标记失效。
    ///
    /// ⚠️ 与紧邻上面那条的分工，别把两者读成重复：上面那条用的是**没有 git 仓库**的目录
    /// （index 为空 ⇒ 身份只能由文件系统那一侧判断），所以"记成 File"在那里是正确行为；
    /// 这条是**真的有 index** 的仓库，身份以 index 为准。两条一起才说明白"两种来源各自管什么"。
    ///
    /// 🔴 **这条不是 `#[cfg(unix)]`**（2026-09-14 改）：真符号链接在 Windows 上要开发者模式才建
    /// 得出来，靠它做 fixture 会让这条**专门测 Windows 那一格**的用例在 Windows 上被排除掉。
    /// 改用 `update-index --cacheinfo 120000` 直接写 index（两个平台都生效，也更贴近真实成因）。
    #[test]
    fn apply_batch_refuses_to_cache_a_symlink_that_was_checked_out_as_a_regular_file() {
        let root = temp_dir("apply-batch-materialized-symlink");
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("real.txt"), b"content\n").unwrap();
        git(&root, &["add", "-A"]);
        let sha = git_rev_parse(&root, ":real.txt");
        git(&root, &["update-index", "--add", "--cacheinfo", &format!("120000,{sha},link.txt")]);

        let mut manifest = LocalManifest::default();
        manifest.entries.insert("link.txt".to_string(), LocalEntry::Symlink { link_target: "real.txt".to_string() });

        // Windows `core.symlinks=false` 的检出结果：普通文件，内容是目标字符串。
        std::fs::write(root.join("link.txt"), b"real.txt").unwrap();
        assert!(!root.join("link.txt").is_symlink(), "前提：磁盘上是普通文件（不是链接）");

        let batch = HashSet::from([root.join("link.txt")]);
        let dirty = AtomicU64::new(0);
        let changed = apply_batch(&root, &batch, &mut manifest, &dirty);

        assert!(changed.is_empty(), "不该把这条当成一次正常变更推出去: {changed:?}");
        assert!(
            matches!(manifest.entries.get("link.txt"), Some(LocalEntry::Symlink { link_target }) if link_target == "real.txt"),
            "旧条目必须原样保留，不能被替换成「内容为目标字符串的 File 条目」: {:?}",
            manifest.entries.get("link.txt")
        );
        assert_eq!(dirty.load(Ordering::SeqCst), 1, "必须标记失效，让下一次同步走全量路径、在那里明确失败");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 本批新增分支其二：index 里有一条只差大小写的兄弟，且两条在本机指向**同一个目录项**
    /// ⇒ 同样不缓存、标记失效（理由同上）。
    ///
    /// 判据是文件身份探针而不是"猜这个平台敏不敏感"，所以在大小写敏感的文件系统（Linux CI）
    /// 上这组输入**不会**触发——用例按平台各自断言，而不是假定某一方。
    #[test]
    fn apply_batch_refuses_to_cache_case_colliding_paths_that_are_one_entry_here() {
        let root = temp_dir("apply-batch-case-collision");
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("Foo.txt"), b"upper\n").unwrap();
        let case_sensitive = !root.join("foo.txt").exists();
        if case_sensitive {
            std::fs::write(root.join("foo.txt"), b"lower\n").unwrap();
            git(&root, &["add", "-A"]);
        } else {
            git(&root, &["add", "-A"]);
            // index 手术造出第二条只差大小写的条目（真实形状：在敏感机器上提交、在不敏感机器
            // 上检出，工作区只存得下一份）。
            let sha = String::from_utf8(
                std::process::Command::new("git").arg("-C").arg(&root).args(["rev-parse", ":Foo.txt"]).output().unwrap().stdout,
            )
            .unwrap();
            git(&root, &["update-index", "--add", "--cacheinfo", &format!("100644,{},foo.txt", sha.trim())]);
        }

        let mut manifest = LocalManifest::default();
        let batch = HashSet::from([root.join("Foo.txt")]);
        let dirty = AtomicU64::new(0);
        let changed = apply_batch(&root, &batch, &mut manifest, &dirty);

        if case_sensitive {
            assert_eq!(changed, vec!["Foo.txt".to_string()], "敏感的文件系统上两条是独立条目，正常记录");
            assert!(matches!(manifest.entries.get("Foo.txt"), Some(LocalEntry::File { .. })));
            assert_eq!(dirty.load(Ordering::SeqCst), 0, "不该无谓地标记失效");
        } else {
            assert!(changed.is_empty(), "两条 index 条目在本机是同一个目录项 ⇒ 不许猜一条塞进缓存: {changed:?}");
            assert!(!manifest.entries.contains_key("Foo.txt"), "缓存里不该出现这条路径（猜错不会有任何提示）");
            assert_eq!(dirty.load(Ordering::SeqCst), 1, "必须标记失效，让下一次同步走全量路径、在那里明确失败");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【reviewer 指出的真实缺口，锁定测试】`strip_prefix(project_root)` 失败（这里用一个
    /// 跟 `project_root` 毫无关系的路径模拟"符号链接运行中改了指向"之后的效果）不能被
    /// 静默吞掉——必须触发 `dirty_full_rescan`，否则违反模块"宁可多扫不能漏"的原则。
    #[test]
    fn apply_batch_marks_dirty_full_rescan_when_a_path_is_not_under_project_root() {
        let root = temp_dir("apply-batch-strip-prefix-fail");
        let unrelated = temp_dir("apply-batch-strip-prefix-fail-unrelated");
        let mut manifest = LocalManifest::default();

        let batch = HashSet::from([unrelated.join("orphan.txt")]);
        let dirty = AtomicU64::new(0);
        let changed = apply_batch(&root, &batch, &mut manifest, &dirty);

        assert!(changed.is_empty(), "算不出相对路径的条目不应该出现在变化列表里");
        assert!(dirty.load(Ordering::SeqCst) > 0, "strip_prefix 失败应该保守地触发全量重扫（失效计数器应该被推进），不能静默跳过");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&unrelated);
    }

    // ── 2026-09-08 生产漏传缺陷修复：epoch 语义的纯 engine 单测 ──────────────────────
    // `ab-reviewer` 的验收要求："不要只验'最后 bool=false'"——下面这条钉住的是"重扫期间
    // 又发生了新失效时，reconcile 绝不能把这次不稳定的快照错误标记成可信"这条不变式本身，
    // 不是只看最终状态。

    /// 正例：重扫前后 `manifest_invalidation_epoch` 没有变化（"稳定"）——`reconcile_if_
    /// stable` 应该成功推进 `reconciled_manifest_epoch`，`needs_full_rescan()` 应该从
    /// `true` 变回 `false`。
    ///
    /// 🔴 **2026-09-10 更正**：原来这里在 `start()` 之后先断言
    /// `!engine.needs_full_rescan()`（"刚启动，初始两个 epoch 都是 0"）——这个前提**不被
    /// `start()` 的实现保证**。`temp_dir()` 在 `start()` 之前用 `create_dir_all` 建好了
    /// `root`，`start()` 内部才创建 notify watcher 并注册 watch；macOS 的 FSEvents 在磁盘
    /// I/O 繁忙时（本地实测：紧跟一次冷编译之后）会把 `root` 目录自己的创建历史当成一条
    /// `Create(Folder)` 事件在 watch 建立后重放，命中 `build_event_handler` 里"检测到目录
    /// Create 就无条件 invalidate"这条**刻意保守**的规则（2026-09-08 生产漏传缺陷修复的
    /// 核心逻辑，就是本文件那条注释）——这不是 bug，是设计要求的行为，只是让"刚启动"这个
    /// 时间点的 epoch 值变得不确定。本机复现：冷编译后连续单跑 5 次，3 次在这一行 panic；
    /// 加诊断打印确认过触发路径就是这个 Create 事件，path 正是 `root` 自己。CI 的
    /// `test-rust` job 走 Linux（`rust:1.91-slim-bookworm`，inotify 后端，没有 FSEvents
    /// 这种历史事件重放机制）从未见过这条失败，所以这个组合此前一直没被抓到。
    ///
    /// 这条测试真正要钉住的不变式（见上面文件头的说明）是 `reconcile_if_stable` 的稳定性
    /// 判定逻辑本身，不是"启动瞬间 epoch 恰好是 0"——后者只是旧写法顺手引入、代码从未
    /// 承诺过的前置假设。改成不对起点做任何假设：`invalidate_manifest` 之后，不管调用前
    /// 的 epoch 是不是已经因为上述原因被顶起过，`needs_full_rescan()` 都必须是 `true`
    /// （失效计数器只增不减，任何起点上再失效一次，都会让它跟从未被 reconcile 过的
    /// `reconciled_manifest_epoch` 不相等）——这条断言本身不依赖起点数值，天然免疫这个竞态。
    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_if_stable_clears_needs_full_rescan_when_epoch_unchanged_during_scan() {
        let root = temp_dir("epoch-stable-reconcile");
        let cfg = sync_config(&[]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        // 模拟一次失效（比如一条新目录 Create 事件被检测到）——不对调用前的 epoch 起点
        // 做任何假设，见上方文档注释。
        invalidate_manifest(&engine.manifest_invalidation_epoch);
        assert!(engine.needs_full_rescan(), "失效发生后必须报告需要重扫");

        // 模拟 sync_now 的用法：重扫前记下 epoch，重扫期间（这里没有真的发生新失效——
        // 这就是"稳定"的场景）完成后传回去 reconcile。
        let epoch_before = engine.current_invalidation_epoch();
        // ...（此处代表真实的 build_local 全量扫描，本测试不需要真的扫，只测 epoch 逻辑）
        let stable = engine.reconcile_if_stable(epoch_before);

        assert!(stable, "重扫期间没有新失效，reconcile 应该判定为稳定并成功");
        assert!(!engine.needs_full_rescan(), "稳定 reconcile 之后不应该再需要重扫");

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反例（这条测试本身就是"不要只验最后 bool=false"的落实）：重扫**期间**又发生了一次
    /// 新失效——`reconcile_if_stable` 必须拒绝把这次快照标记成可信，`needs_full_rescan()`
    /// 必须仍然是 `true`。用旧版 `AtomicBool + store(false)` 的实现在这个场景下会犯的
    /// 错误正是：无条件清零，把仍然不可信的状态错误标记为可信。
    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_if_stable_refuses_to_clear_when_a_new_invalidation_happens_during_scan() {
        let root = temp_dir("epoch-unstable-reconcile");
        let cfg = sync_config(&[]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        invalidate_manifest(&engine.manifest_invalidation_epoch);
        let epoch_before = engine.current_invalidation_epoch();

        // 模拟"重扫期间又有新目录 Create"：在 reconcile 之前，epoch 又往前走了一次。
        invalidate_manifest(&engine.manifest_invalidation_epoch);

        let stable = engine.reconcile_if_stable(epoch_before);

        assert!(!stable, "重扫期间发生了新失效，reconcile 必须判定为不稳定");
        assert!(engine.needs_full_rescan(), "不稳定的 reconcile 之后必须仍然需要重扫——不能被这次扫描悄悄清掉");

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【生产漏传缺陷止血方案第①层，直接验证"检测到目录 Create 就无条件 invalidate"这个
    /// 动作本身】`daemon::server::tests` 里的 pending-registration 回归测试为了不依赖真实
    /// notify 时序，直接用 test-only 手段推进 epoch，测的是"sync_now 消费失效标记"那一半
    /// ——那条测试不会因为这里退回旧逻辑而变红（它压根不经过 `build_event_handler`）。这条
    /// 反过来，专门钉住"检测到目录 Create 就无条件 invalidate"这个动作真的发生了：用真实
    /// notify 事件（`std::fs::create_dir`），轮询等 `needs_full_rescan()` 变成 `true`，
    /// 预算给得比补注册本身的耗时窗口短得多——只需要"Create 事件被 notify 分发 + 回调跑
    /// 一遍"这一小段，不需要等补注册整个流程（`.watch()` 调用本身）完成。
    ///
    /// 【反证】把 `build_event_handler` 里"无条件 invalidate"退回"只在 try_send 失败时才
    /// invalidate"，这条测试会稳定超时失败——正常单个目录创建不会撑爆 256 容量的 channel，
    /// try_send 几乎总是成功，旧代码在这个场景下永远不会 invalidate。
    ///
    /// 🔴 **2026-09-10 更正**：原来这里在 `start()` 之后先断言 `!engine.needs_full_rescan()`
    /// （"刚启动不应该需要重扫"），跟
    /// `reconcile_if_stable_clears_needs_full_rescan_when_epoch_unchanged_during_scan` 同一
    /// 根因（那条测试的文档注释有完整机制说明）——`root` 自己的创建事件在磁盘 I/O 繁忙时
    /// 可能被 FSEvents 重放，让"刚启动"这个时间点的 epoch 不再确定是 0。本机复现：冷编译后
    /// 连续单跑 8 次，6 次在这一行 panic。
    ///
    /// 改法不是简单删掉这行断言——那样如果启动后 epoch 恰好已经因为上述原因被顶起过，
    /// 下面 `wait_until(|| engine.needs_full_rescan(), ...)` 会立刻命中一个**已经存在**的
    /// 失效状态就直接返回，这条测试就不再证明"创建 `newmodule` 这个动作触发了 invalidate"，
    /// 而是可能什么都没测（哪怕 `build_event_handler` 对新目录的 invalidate 逻辑整个被删掉，
    /// 这条测试仍会因为这次偶然的 spurious 事件而碰巧通过）——§107 那一类"mutation 测试
    /// 也会假绿"的同构：真正起作用的检查点被一个功能重叠的"邻居"（这里是启动时的 spurious
    /// 失效）顶替了。改成**相对**epoch 比较：记下创建 `newmodule` 之前那一刻的 epoch，
    /// 之后等待 epoch **严格大于**这个基线——不管基线本身是不是已经被顶起过，只要
    /// `newmodule` 的创建没有被检测到，这个条件就不会满足，`wait_until` 会照常超时失败；
    /// 检测到了，epoch 必然继续往前走，条件必然满足。反证仍然成立（见上方段落），改法本身
    /// 也可以用同一个反证复核：退回旧的"只在 try_send 失败时才 invalidate"，这条测试同样会
    /// 稳定超时——因为 `epoch_before` 之后再没有任何东西推进 epoch。
    #[tokio::test(flavor = "multi_thread")]
    async fn creating_a_new_directory_marks_the_manifest_invalid_before_registration_completes() {
        let root = temp_dir("create-dir-invalidates-immediately");
        let cfg = sync_config(&[]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        let epoch_before = engine.current_invalidation_epoch();

        std::fs::create_dir(root.join("newmodule")).unwrap();

        wait_until(|| engine.current_invalidation_epoch() > epoch_before, WAIT_UNTIL_TIMEOUT).await;

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pick_canary_dirs_returns_empty_for_no_watched_dirs() {
        assert!(pick_canary_dirs(&[]).is_empty());
    }

    #[test]
    fn pick_canary_dirs_does_not_duplicate_when_only_one_directory_is_watched() {
        let dirs = vec![".".to_string()];
        let picks = pick_canary_dirs(&dirs);
        assert_eq!(picks, vec![&".".to_string()], "只有一个目录时不应该把同一个目录选两遍");
    }

    #[test]
    fn pick_canary_dirs_picks_first_and_last_when_multiple_are_watched() {
        let dirs = vec![".".to_string(), "a".to_string(), "b".to_string(), "c".to_string()];
        let picks = pick_canary_dirs(&dirs);
        assert_eq!(picks, vec![&".".to_string(), &"c".to_string()]);
    }

    /// 【Phase 3 层②，失败路径的真实验证】不伪造一个会失败的 notify watcher（在这台机器
    /// 上做不到——已实测的失效场景需要真的越过 4096 这个阈值，那条路径由
    /// `register::register_watches_rejects_when_directory_count_exceeds_the_macos_safe_
    /// limit` 覆盖）——这里直接测 `verify_registration_with_canaries` 这个函数本身：给它
    /// 一个真实存在的目录、但一个**永远不会被任何人更新**的 `manifest`（不接真实
    /// `WatchEngine` 的归并管线），模拟"哨兵文件写进了磁盘，但监听完全没把它同步进
    /// manifest"这个症状本身——不管背后真实原因是阈值、是权限、还是别的什么，这条测试
    /// 验证的是"探测到症状就必须拒绝"这个行为本身。
    #[tokio::test(flavor = "multi_thread")]
    async fn verify_registration_with_canaries_fails_when_nothing_updates_the_manifest() {
        let root = temp_dir("canary-timeout");
        let manifest = Arc::new(StdMutex::new(LocalManifest::default()));

        let result = verify_registration_with_canaries(&manifest, &root, &[".".to_string()]).await;

        let err = result.expect_err("manifest 永远不会被更新时，哨兵验证应该超时失败，不能返回 Ok 假装监听在正常工作");
        let err_text = format!("{err:#}");
        assert!(err_text.contains("自检失败"), "错误信息应该清楚说明这是自检失败，不是别的无关错误: {err_text}");

        // 验证失败也不该在用户真实工程目录里留下哨兵文件。
        let leftover: Vec<_> = std::fs::read_dir(&root).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        assert!(leftover.is_empty(), "验证失败时也应该清理掉哨兵文件，不能留在工程目录里: {leftover:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【Phase 3 层②，成功路径的清理验证】所有其它调用 `WatchEngine::start()` 的测试都
    /// 已经隐式验证过"成功路径能跑通"（如果哨兵验证失败，那些测试的 `.expect("启动引擎
    /// 不应失败")` 会直接 panic）——这条测试额外锁定一件那些测试没有专门检查过的事：
    /// 哨兵文件用完之后真的从磁盘上消失了，不会作为垃圾文件遗留在用户的真实工程目录里。
    #[tokio::test(flavor = "multi_thread")]
    async fn start_leaves_no_canary_files_behind_after_a_successful_registration() {
        let root = temp_dir("canary-cleanup");
        let cfg = sync_config(&[]);
        let engine = WatchEngine::start(root.clone(), cfg).await.expect("启动引擎不应失败");

        let leftover: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".forge-watch-canary-"))
            .collect();
        assert!(leftover.is_empty(), "哨兵文件不应该在 WatchEngine::start() 返回后还留在工程目录里: {leftover:?}");

        engine.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
