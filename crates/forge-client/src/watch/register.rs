//! 注册 watch（docs/client/02「监听根 = 工程根，`sync.exclude` 目录不注册 watch」）。
//!
//! **为什么不是"整棵树递归 watch 一次，事件到了再过滤"**：`notify` 的 `RecursiveMode::
//! Recursive` 只有"watch 这整棵子树"和"只 watch 这一层"两种粒度，没有"watch 这棵树但跳过
//! 某些子目录"的内建能力。如果对工程根整体开 `Recursive`，`build/` 目录在一次 Gradle
//! 构建期间产生的海量写入事件会先被内核送进 notify 的事件队列、再被这里的代码收到、再被
//! 过滤掉——"从源头消除噪音"要求的是这些事件**从来不会被内核放进队列**，只有对每个
//! **未被排除**的目录单独调用 `NonRecursive` watch 才能做到这件事：这也解释了为什么
//! docs 会专门提醒 Linux `max_user_watches` 可能不够——这个实现策略天然是"目录数量越多，
//! 消耗的 inotify watch 越多"，不是巧合，是同一个设计决策的两面。
//!
//! 新建的子目录（比如新建一个 module）需要动态补注册——这一层只提供"给定一棵树，算出/
//! 注册该 watch 的目录集合"这个能力，动态补注册的驱动逻辑在 `engine.rs`（收到
//! `Create` 事件、发现是目录、判断没被排除，再调这里的单目录注册函数）。
//!
//! **【真实静默失效，已实测阈值，两个平台的"检测→拒绝"都接在这里】**大规模真实工程
//! （acme_android 完整版 4311 个目录）上 deploy-runner 撞到过"注册成功、初始扫描
//! 正确，但之后新建的文件永远不会被监听到，`dirtyFullRescan` 也不置位——没有任何错误
//! 信号"这个真实缺口，直接违反本模块通篇贯彻的"宁可多扫不能漏"原则。用独立复现工具
//! （`examples/watch_scale_repro.rs`，三轴解耦矩阵：目录数/嵌套深度/文件总数）实测锁定：
//! **macOS 上这是一个精确阈值，4095 个已注册目录一切正常，4096（=2^12）起完全静默失效
//! ——不是渐进式劣化，是全有全无（首/中/尾采样的哨兵同时失效）**；深度（测到 10 层）和
//! 文件总数（测到 5 万）都用真实反例排除，唯一自变量是"已注册 watch 的目录总数"。这个
//! 数字不是 Apple 文档承诺的常量，是这台机器这个 macOS 版本 + notify 8.2.0 实测出来的，
//! 见 `check_macos_watch_count_limit` 的文档注释。Linux 的对应机制是 `check_inotify_
//! watch_limit`——docs 早就要求了，函数也早就写了，但在这次接线之前从来没有任何生产代码
//! 调用过它（跟 `build_locked` 是同一类"写了但没人调"的缺口）。这次两个平台的检查都接在
//! 同一处：`register_watches_under` 真正调用第一个 `.watch()` 之前——**必须在动手注册
//! 之前就知道会不会超限**，晚一步拒绝没有意义：这个失效模式是全有全无的，如果先注册了
//! 一部分目录才发现超限，已经注册的那部分不会是"部分能用"，是整批（包括已经注册的）
//! 都会静默失效。

use std::path::Path;

use anyhow::{Context, Result};
use globset::GlobSet;
use notify::{RecursiveMode, Watcher};
use walkdir::WalkDir;

use crate::sync::full_tar::forward_slash_path;

/// 相对路径是否命中 `exclude`——目录路径额外多试一次"带尾斜杠"的形式（`**/build/**`
/// 这类模式命中的是"`build/` 目录下的内容"，对目录本身按 `forward_slash_path` 算出来的
/// 裸路径不一定能直接命中，取决于具体 glob 写法；两种都试一次比只试一种更不容易漏判——
/// 漏判的后果是"该排除的目录被监听了"，多产生一些噪音事件，不是致命问题，但既然多一次
/// `is_match` 调用几乎零成本，就不留这个不确定性）。
fn is_excluded(rel: &str, exclude: &GlobSet) -> bool {
    exclude.is_match(rel) || exclude.is_match(format!("{rel}/"))
}

/// 走一遍工程树，对每一个"没被 `exclude` 命中"的目录单独注册一个 `NonRecursive` watch
/// （根目录本身即使字面上会被某条 exclude 规则命中也必须保留——那没有意义，工程根不可能
/// 排除自己）。命中的目录整个剪枝，不下钻——这是"从源头不订阅"的落地方式。
///
/// 返回值：实际注册了 watch 的目录相对路径集合（`.` 代表根目录本身）——`engine.rs` 拿去
/// 判断"这个新建目录之前是不是已经被祖先的 `Recursive` watch 覆盖到了"没有意义（这里全是
/// `NonRecursive`），但测试需要断言"到底 watch 了哪些目录"，所以返回出来而不是内部吞掉。
pub fn register_watches(watcher: &mut dyn Watcher, project_root: &Path, exclude: &GlobSet) -> Result<Vec<String>> {
    Ok(register_watches_under(watcher, project_root, project_root, exclude)?.watched_dirs)
}

/// 一次注册的结果——`watched_dirs` 给 `register_watches` 的测试断言"到底 watch 了哪些
/// 目录"用；`files` 是这次 walk 顺带发现的文件相对路径，只有 `watch_new_directory_subtree`
/// （动态补注册）会用到它。
#[derive(Debug, Default)]
pub struct RegisterResult {
    pub watched_dirs: Vec<String>,
    pub files: Vec<String>,
}

/// `register_watches`/`watch_new_directory_subtree` 共用的过滤规则——是否要把这个目录
/// 纳入 watch 候选集合。两遍 walk（下面的"只数数"预检查 + 真正注册）必须用**同一份**
/// 判断，不能各写一份、慢慢漂移出两套不一致的标准。
fn dir_filter_entry<'a>(project_root: &'a Path, exclude: &'a GlobSet) -> impl Fn(&walkdir::DirEntry) -> bool + 'a {
    move |entry: &walkdir::DirEntry| {
        if entry.path() == project_root {
            return true;
        }
        if !entry.file_type().is_dir() {
            // 非目录条目不参与"要不要剪枝"的判断——`filter_entry` 返回 false 对文件的
            // 效果只是"不 yield 这一条"，不影响遍历，真正需要剪枝的只有目录。
            return true;
        }
        match entry.path().strip_prefix(project_root).ok().and_then(|rel| forward_slash_path(rel).ok()) {
            Some(rel) => !is_excluded(&rel, exclude),
            None => true, // 路径算不出来（非 UTF-8 之类），保守不剪枝，交给下面的注册逻辑处理
        }
    }
}

/// 【deploy-runner 真实环境复测发现的真实缺口，这次修的】`register_watches_under` 撞到
/// "目录数超过平台安全上限"时用这个类型包一层，不是普通 `anyhow!`/`bail!`——
/// `WatchEngine::start()` 需要能从一个 `anyhow::Error` 里 downcast 出"这是不是那一种已知
/// 的、可以安全降级的失败"，而不是把 `register_watches`/`register_watches_under` 的返回
/// 类型整个改掉（那样 `watch_new_directory`/`watch_new_directory_subtree`——动态补注册
/// 路径——也要跟着改，波及面远大于这次真正要解决的问题）。真实撞到的场景：
/// acme_android 需要监听 4312 个目录，排掉所有非构建目录还剩 3864，依然超过
/// `MACOS_WATCH_COUNT_SAFE_LIMIT`（3500）——但这个工程本身是个可用 git 仓库，
/// `daemon::server::sync_now` 走 git 基线路径时本来就不依赖 watcher（`gitlocal::status`
/// 的未提交差异检测完全来自 `git status`），继续硬失败挡住整条同步链路没有必要。
#[derive(Debug)]
pub struct WatchCountLimitExceeded {
    pub message: String,
}

impl std::fmt::Display for WatchCountLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for WatchCountLimitExceeded {}

/// 第一遍 walk：**只数数，不碰 watcher**——两道平台专属的"够不够"检查
/// （`check_macos_watch_count_limit`/`check_inotify_watch_limit`）必须在第一次
/// `.watch()` 调用之前就知道答案：`.watch()` 本身没有廉价的"先问问还能不能再加一个"
/// 接口，如果边走边注册、注册到一半才发现超限，已经注册的那些不会保留"部分能用"的
/// 状态（本文件头注释「全有全无」），倒着撤销已经注册的 watch 既麻烦又没有意义——
/// 不如先用一次纯目录遍历（没有任何 `.watch()` 调用，成本是 walkdir 本身的 I/O，跟
/// `.watch()` 动辄 100ms+ 的开销不是一个数量级）把数字算出来，再决定要不要动手。
fn count_candidate_dirs(project_root: &Path, walk_start: &Path, exclude: &GlobSet) -> Result<usize> {
    let walker = WalkDir::new(walk_start).follow_links(false).into_iter().filter_entry(dir_filter_entry(project_root, exclude));
    let mut count = 0usize;
    for entry in walker {
        let entry = entry.context("walk 工程目录失败（预检查阶段）")?;
        if entry.file_type().is_dir() {
            count += 1;
        }
    }
    Ok(count)
}

/// `register_watches`/`watch_new_directory_subtree` 共用的核心 walk 逻辑——`walk_start`
/// 是这次 walk 从哪个目录开始（初始注册是 `project_root` 本身；动态补注册是新建的子
/// 目录），`exclude` 的匹配**永远相对 `project_root` 计算**（exclude 规则本身就是相对
/// 工程根写的，不因为这次从子目录开始 walk 就改变基准）。
///
/// **先用 `count_candidate_dirs` 单独走一遍数数、过两道平台专属阈值检查，通过了才走
/// 这遍真正注册的 walk**——但真正注册这一遍，`.watch(目录)` 和"枚举它的直接子项"必须
/// 保持在同一次 walk 里、且顺序是"先 watch 这个目录、walkdir 才继续下钻进它、才列出它
/// 的直接文件"，**不能拆成"先收集全部目录列表、再统一注册"两步**：曾经这样拆过，
/// 拆开会在"walkdir 枚举到这个目录"和"这个目录的 watch 真正生效"之间制造一个窗口——
/// 如果有文件恰好在这个窗口内被创建，它既不会出现在这次 walk 的文件清单里（walk 枚举
/// 这个目录内容的时候文件还不存在），也不会被后续才生效的 watch 捕捉到（walk 早就走过
/// 这个目录了，不会回头再看一眼），会被永久漏掉——不是理论推演，是真实改错过一次：
/// `files_created_in_a_newly_created_directory_are_picked_up` 这条测试从稳定通过变成
/// 稳定超时失败，revert 这个顺序改动之后测试立刻恢复通过，才定位到这条顺序依赖。
/// 现在的写法是"先数数（单独一遍纯遍历）→ 检查阈值 → 再走一遍原来那种边走边注册的
/// walk"，两遍 walk 的 I/O 成本相对 `.watch()` 本身的开销可以忽略，用一次额外遍历
/// 换来"检查在先、注册顺序不变"两者都要，不是二选一。
///
/// **已知的范围限制**：这两道检查只覆盖"这一次 walk 里要注册的目录数"，`watch_new_
/// directory_subtree`（动态补注册）每次只检查这一棵新增子树自己的目录数，不检查"这棵
/// 子树注册完之后，整个工程目前累计的 watch 总数会不会因此越过阈值"——工程一开始在
/// 阈值以下、后续通过多次小规模新建目录（比如陆续新建几十个 module）慢慢爬过阈值的
/// 场景，这里还没有覆盖，是一个已知的、比这次修复范围更大的后续工作（需要在 `WatchEngine`
/// 里维护一个跨调用的累计计数器），不是遗漏，是刻意限定的这次范围。
fn register_watches_under(watcher: &mut dyn Watcher, project_root: &Path, walk_start: &Path, exclude: &GlobSet) -> Result<RegisterResult> {
    let candidate_count = count_candidate_dirs(project_root, walk_start, exclude)?;

    // 【两处都用 WatchCountLimitExceeded 包一层，不是普通 bail!】调用方（`WatchEngine::
    // start()`）需要能区分"目录数超过平台安全上限"这一种已知的、可以安全降级成
    // "watch disabled"的失败，跟其它任何原因的失败（真正的 IO 错误、notify 内部错误）——
    // 后者不该被同一套降级逻辑悄悄吞掉。downcast 这个类型就是那道区分线，见其文档注释。
    #[cfg(target_os = "macos")]
    if let Some(message) = check_macos_watch_count_limit(candidate_count).error_message() {
        return Err(WatchCountLimitExceeded { message }.into());
    }
    let inotify_check = check_inotify_watch_limit(candidate_count).context("检查 inotify watch 上限失败")?;
    if let Some(message) = inotify_check.error_message() {
        return Err(WatchCountLimitExceeded { message }.into());
    }

    let mut result = RegisterResult::default();
    let walker = WalkDir::new(walk_start).follow_links(false).into_iter().filter_entry(dir_filter_entry(project_root, exclude));

    for entry in walker {
        let entry = entry.context("walk 工程目录失败")?;
        let rel = if entry.path() == project_root { ".".to_string() } else { forward_slash_path(entry.path().strip_prefix(project_root).context("计算相对路径失败")?).context("路径包含非 UTF-8 字符")? };
        if entry.file_type().is_dir() {
            watcher.watch(entry.path(), RecursiveMode::NonRecursive).with_context(|| format!("注册 watch 失败: {}", entry.path().display()))?;
            result.watched_dirs.push(rel);
        } else if entry.file_type().is_file() {
            result.files.push(rel);
        }
    }

    Ok(result)
}

/// 单个已知非排除目录的动态补注册（`engine.rs` 收到 `Create` 事件、确认是目录且没被
/// 排除后调用）——**只注册这一个目录，不管它底下已经有什么**。跟 `register_watches`
/// 里单个目录的注册逻辑必须是同一份判断（`is_excluded`），不能出现"初始注册用一套标准、
/// 动态补注册用另一套标准"这种账本不一致。
pub fn watch_new_directory(watcher: &mut dyn Watcher, project_root: &Path, dir_abs_path: &Path, exclude: &GlobSet) -> Result<bool> {
    // 【reviewer 指出，已修】`strip_prefix` 失败原来被 `.ok()` 悄悄吞成"跟被排除一样"的
    // `Ok(false)`——两者语义完全不同：被排除是"我们知道这个目录不该被监听"的确定判断，
    // `strip_prefix` 失败是"这个路径跟工程根的关系算不出来"，通常意味着 `canonicalize()`
    // 时假设的路径基准后来失效了（工程目录被移动之类），调用方需要能区分这两种情况——
    // 改成 `Err`，让调用方（`engine.rs`）能识别出这是异常，触发全量重扫兜底,不是假装
    // 这是一次正常的"排除"判断。
    let rel = dir_abs_path.strip_prefix(project_root).with_context(|| format!("{} 不在工程根 {} 之下", dir_abs_path.display(), project_root.display()))?;
    let rel = forward_slash_path(rel).context("路径包含非 UTF-8 字符")?;
    if is_excluded(&rel, exclude) {
        return Ok(false);
    }
    watcher.watch(dir_abs_path, RecursiveMode::NonRecursive).with_context(|| format!("注册 watch 失败: {}", dir_abs_path.display()))?;
    Ok(true)
}

/// 新建目录的动态补注册，**递归版**——`engine.rs` 用这个而不是 `watch_new_directory`：
/// `mkdir -p a/b/c` 这类一次性创建多层嵌套目录的操作（新建 module、`git checkout` 之类）
/// 会在"收到 `a` 的 Create 事件"和"给 `a` 真正注册上 watch"之间的这段窗口内，把 `a/b/c`
/// 都创建好——如果只 watch `a` 本身、不主动补一次 walk，`a/b`/`a/b/c` 内已经存在的文件
/// 会被永久漏掉（不是"晚一点才被发现"，是"根本不会有任何事件产生"，因为这些目录从来
/// 没被注册过 watch）。**真实踩到的坑，不是理论推演**：第一版只 `watch_new_directory`
/// 单个目录，`files_created_in_a_newly_created_directory_are_picked_up` 这条测试
/// （`create_dir_all("newmodule/src")` 一次建两层）稳定超时失败，加上这个递归版本之后
/// 才通过。
pub fn watch_new_directory_subtree(watcher: &mut dyn Watcher, project_root: &Path, dir_abs_path: &Path, exclude: &GlobSet) -> Result<RegisterResult> {
    // 同 `watch_new_directory`——`strip_prefix` 失败是 `Err`，不是悄悄当成"被排除"处理。
    let rel = dir_abs_path.strip_prefix(project_root).with_context(|| format!("{} 不在工程根 {} 之下", dir_abs_path.display(), project_root.display()))?;
    let rel = forward_slash_path(rel).context("路径包含非 UTF-8 字符")?;
    if is_excluded(&rel, exclude) {
        return Ok(RegisterResult::default());
    }
    register_watches_under(watcher, project_root, dir_abs_path, exclude)
}

/// docs/client/02「Linux：inotify `max_user_watches` 默认 8192 对 26000 文件必然不够——
/// daemon 启动时检查，不足则明确报错并给出 sysctl 提示，不静默降级」。
///
/// 【接线】这个函数写好之后有一段时间没有被任何生产代码调用过（跟 forge-runner 那次
/// `build_locked` 定义了但没有写者是同一类"写了但没人调"的缺口，只是这次文档已经如实
/// 标注是"下一片接线"，不是误导性承诺）——现在接进 `register_watches_under`，真正开始
/// 注册 watch 之前调用，见本文件头部的说明。
///
/// 【验证边界，如实标注】这台开发机是 macOS，`/proc/sys/fs/inotify/max_user_watches`
/// 不存在——这条函数的逻辑（读一个文本文件、`parse::<u64>()`、跟目录数比大小）**没有
/// 在真实 Linux 环境跑过**，只能保证"文件不存在时的行为符合预期"（macOS 上这条路径天生
/// 走不到 inotify，函数应该直接判定"这项检查不适用"，不是报错）——这条判断本身是在
/// macOS 上验证过的，但"真的读到一个 Linux 上的数字、真的跟一个真实 watch 数比较"这条
/// 路径没有验证环境。
pub fn check_inotify_watch_limit(required_watches: usize) -> Result<InotifyWatchLimitCheck> {
    const PROC_PATH: &str = "/proc/sys/fs/inotify/max_user_watches";
    let raw = match std::fs::read_to_string(PROC_PATH) {
        Ok(raw) => raw,
        // 不是 Linux（或者这台 Linux 没有这个文件，理论上不会发生但不该因此崩溃）——
        // 这项检查天生不适用，不是"检查失败"。
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(InotifyWatchLimitCheck::NotApplicable),
        Err(err) => return Err(err).with_context(|| format!("读取 {PROC_PATH} 失败")),
    };
    let limit: u64 = raw.trim().parse().with_context(|| format!("{PROC_PATH} 内容不是预期的数字: {raw:?}"))?;
    if (required_watches as u64) > limit {
        Ok(InotifyWatchLimitCheck::Insufficient { limit, required: required_watches as u64 })
    } else {
        Ok(InotifyWatchLimitCheck::Sufficient { limit })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InotifyWatchLimitCheck {
    /// 不是 Linux，或者这项检查不适用——不代表"检查通过"，是"这项检查跟这台机器无关"。
    NotApplicable,
    Sufficient { limit: u64 },
    Insufficient { limit: u64, required: u64 },
}

impl InotifyWatchLimitCheck {
    /// docs「不足则明确报错并给出 sysctl 提示，不静默降级」——调用方（`register_watches_
    /// under`）拿这条信息直接终止注册，不是记一条日志就继续。
    pub fn error_message(&self) -> Option<String> {
        match self {
            InotifyWatchLimitCheck::Insufficient { limit, required } => Some(format!(
                "inotify watch 数量不够：这个工程需要监听 {required} 个目录，但 fs.inotify.max_user_watches 只有 {limit}。\n请提高上限：sudo sysctl fs.inotify.max_user_watches={}（或更大的值）", required.next_power_of_two().max(limit * 2)
            )),
            _ => None,
        }
    }
}

/// 【真实静默失效，已实测阈值】macOS 上 `notify` 的 FSEvents 后端每次 `.watch()` 调用都会
/// 用当前累计的全部路径**重建整个 `FSEventStream`**（`stop()` 停旧线程 → `append_path`
/// → `run()` 重新 `FSEventStreamCreate` 起新线程，见 `notify` 8.2.0 `src/fsevent.rs`
/// `watch_inner`/`stop`/`run` 三个函数——这不是猜测，是读了 vendor 进来的 crate 源码
/// 确认的）。用独立复现工具（`examples/watch_scale_repro.rs`，直接调生产代码
/// `WatchEngine::start()`，三轴解耦矩阵：目录数/嵌套深度/文件总数）在这台开发机上实测
/// 锁定了一个精确阈值：**4095 个已注册目录一切正常，4096（=2^12）起完全静默失效——不是
/// 渐进式劣化，是全有全无**（首/中/尾采样的哨兵文件同时失效，没有出现过任何一次部分
/// 命中）；深度（测到 10 层，覆盖 Android 工程典型嵌套深度）和文件总数（测到 5 万）都
/// 用真实反例排除，唯一自变量是"已注册 watch 的目录总数"。
///
/// **4096 这个数字不是 Apple 文档承诺的常量**——是这台机器这个 macOS 版本 + notify 8.2.0
/// 版本实测出来的，换系统版本/notify 版本可能漂移，所以 `MACOS_WATCH_COUNT_SAFE_LIMIT`
/// 没有直接拿实测到的 4095 当上限，留了安全余量（约 15%）。这条检查本身也不是"彻底解决
/// 问题"——只是把"静默失效"变成"明确拒绝"，根治（比如拆成多个 `RecommendedWatcher`
/// 实例分摊）是另一件事，见团队内部调查记录。
pub const MACOS_WATCH_COUNT_SAFE_LIMIT: usize = 3500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosWatchCountCheck {
    Sufficient,
    Insufficient { limit: usize, required: usize },
}

impl MacosWatchCountCheck {
    pub fn error_message(&self) -> Option<String> {
        match self {
            MacosWatchCountCheck::Insufficient { limit, required } => Some(format!(
                "这个工程需要监听 {required} 个目录，超过 macOS 文件监听在这台机器上实测安全的上限 {limit}。\n\
                 这不是配置问题：notify/FSEvents 在超过某个阈值（实测精确为 4096）后会完全静默失效，不报任何错误，\n\
                 继续注册只会得到一个看起来在运行、实际上收不到任何事件的监听器。\n\
                 请缩小监听范围（调整 .forge/config.toml 的 [sync] exclude，排掉不需要同步的大目录），\n\
                 或改用 `forge pull` 等不依赖文件监听的路径。"
            )),
            MacosWatchCountCheck::Sufficient => None,
        }
    }
}

/// `#[cfg(target_os = "macos")]`——不像 `check_inotify_watch_limit` 靠读一个 `/proc` 文件
/// 是否存在来运行时判断适不适用（inotify 的限制来自 Linux 内核，`/proc` 文件在不在场是
/// 一个可靠的运行时信号）：这条限制的根源是 `notify` crate 编译期选中的**后端实现**
/// （macOS 上选 `fsevent.rs`），不是运行时能探测的系统特征，所以这里直接用编译期
/// `cfg` 门控，跟"这个限制到底来自哪个平台"这件事的真实原因保持一致，不用运行时判断
/// 硬凑一个跟 inotify 检查一样的接口。
#[cfg(target_os = "macos")]
pub fn check_macos_watch_count_limit(required_watches: usize) -> MacosWatchCountCheck {
    if required_watches > MACOS_WATCH_COUNT_SAFE_LIMIT {
        MacosWatchCountCheck::Insufficient { limit: MACOS_WATCH_COUNT_SAFE_LIMIT, required: required_watches }
    } else {
        MacosWatchCountCheck::Sufficient
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::EventHandler;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-watch-register-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn exclude_set(patterns: &[&str]) -> GlobSet {
        let mut builder = globset::GlobSetBuilder::new();
        for p in patterns {
            builder.add(globset::Glob::new(p).unwrap());
        }
        builder.build().unwrap()
    }

    /// 【真实 notify watcher，不是 mock】这条测试要验证的性质本身就是"OS 层面到底注册了
    /// 哪些 watch"——用一个吞掉所有事件的空回调，只关心 `register_watches` 的返回值和
    /// 有没有报错，不关心真实事件（事件流的验证在 `engine.rs` 的测试里）。
    #[test]
    fn excluded_directories_are_pruned_and_never_receive_a_watch() {
        let root = temp_dir("exclude-pruning");
        std::fs::create_dir_all(root.join("main/src")).unwrap();
        std::fs::create_dir_all(root.join("main/build/outputs")).unwrap();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join(".gradle/caches")).unwrap();

        let exclude = exclude_set(&[".git", ".git/**", "**/build/**", ".gradle/**"]);

        struct NoopHandler;
        impl EventHandler for NoopHandler {
            fn handle_event(&mut self, _event: notify::Result<notify::Event>) {}
        }
        let mut watcher = notify::recommended_watcher(NoopHandler).expect("创建 watcher 不应失败");

        let watched = register_watches(&mut watcher, &root, &exclude).expect("register_watches 不应失败");

        assert!(watched.contains(&".".to_string()), "根目录本身必须被 watch");
        assert!(watched.contains(&"main".to_string()));
        assert!(watched.contains(&"main/src".to_string()));
        assert!(!watched.iter().any(|p| p.starts_with("main/build")), "build/ 及其子目录不应该出现在 watch 列表里: {watched:?}");
        assert!(!watched.iter().any(|p| p.starts_with(".git")), ".git/ 不应该出现在 watch 列表里: {watched:?}");
        assert!(!watched.iter().any(|p| p.starts_with(".gradle")), ".gradle/ 不应该出现在 watch 列表里: {watched:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn watch_new_directory_respects_the_same_exclude_rules() {
        let root = temp_dir("watch-new-dir");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(root.join("main/build")).unwrap();

        let exclude = exclude_set(&["**/build/**"]);

        struct NoopHandler;
        impl EventHandler for NoopHandler {
            fn handle_event(&mut self, _event: notify::Result<notify::Event>) {}
        }
        let mut watcher = notify::recommended_watcher(NoopHandler).expect("创建 watcher 不应失败");

        let registered_build = watch_new_directory(&mut watcher, &root, &root.join("main/build"), &exclude).expect("不应失败");
        assert!(!registered_build, "build/ 目录不应该被动态补注册 watch");

        std::fs::create_dir_all(root.join("main/newmod")).unwrap();
        let registered_newmod = watch_new_directory(&mut watcher, &root, &root.join("main/newmod"), &exclude).expect("不应失败");
        assert!(registered_newmod, "新建的非排除目录应该被补注册 watch");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn check_inotify_watch_limit_is_not_applicable_on_this_machine() {
        // 这台开发机是 macOS——这条测试锁住的是"文件不存在时不报错、判定成 NotApplicable"
        // 这条路径，不是"读到真实 Linux 数字"那条路径（那条没有验证环境，见模块文档）。
        let result = check_inotify_watch_limit(100).expect("不应该报错");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(result, InotifyWatchLimitCheck::NotApplicable);
        #[cfg(target_os = "linux")]
        {
            // 万一真的在 Linux CI 上跑到这条测试，就顺手断言一下真实结果的形状是合理的。
            // 这句注释写的"万一"在 2026-08-26 成真了：GitLab CI 的 Linux runner 第一次跑
            // `cargo test --workspace` 就走到了这里。
            match result {
                InotifyWatchLimitCheck::Sufficient { limit } => assert!(limit > 0),
                // `limit: _` 而不是 `limit`：这一支不断言它，绑定了却不用会触发
                // `unused_variables`，而 clippy 那一步带 `-D warnings`，在 Linux 上会**直接
                // 判为 error**。不断言 limit 是有意的——它是机器的 inotify 上限，各机器不同，
                // 断言具体值必然 flaky；required 才是这个用例真正要验的东西。
                InotifyWatchLimitCheck::Insufficient { limit: _, required } => assert_eq!(required, 100),
                InotifyWatchLimitCheck::NotApplicable => panic!("Linux 上不应该判定成 NotApplicable"),
            }
        }
    }

    #[test]
    fn insufficient_check_produces_an_actionable_error_message() {
        let check = InotifyWatchLimitCheck::Insufficient { limit: 8192, required: 26000 };
        let msg = check.error_message().expect("应该有错误信息");
        assert!(msg.contains("8192"));
        assert!(msg.contains("26000"));
        assert!(msg.contains("sysctl"), "错误信息应该给出可执行的修复命令，不能只说'不够': {msg}");
    }

    #[test]
    fn sufficient_check_produces_no_error_message() {
        let check = InotifyWatchLimitCheck::Sufficient { limit: 8192 };
        assert!(check.error_message().is_none());
    }

    /// 【真实静默失效的修复，端到端验证】不是只测 `check_macos_watch_count_limit` 这个纯函数
    /// 的返回值（那测不出"接线"这件事本身）——真的创建 `MACOS_WATCH_COUNT_SAFE_LIMIT + 1`
    /// 个真实目录，走真实 `register_watches`，断言它返回 `Err` 且错误信息里带着这台机器
    /// 实测出来的那个阈值。**这条测试很快，不是巧合**：`register_watches_under` 先用
    /// `count_candidate_dirs` 数完数、发现超限就直接 `bail!`，一次真正的 `.watch()` 调用
    /// 都不会发生（`.watch()` 本身动辄 100ms+，3500 个目录真的挨个 watch 一遍要跑好几分钟，
    /// 这条测试的写法本身就是对"检查必须在第一次 `.watch()` 之前生效"这条设计约束的
    /// 间接验证——如果哪天有人不小心把检查挪到了 watch 循环之后，这条测试会从秒级变成
    /// 分钟级，而不是简单地失败，这个信号本身也值得记录）。
    #[cfg(target_os = "macos")]
    #[test]
    fn register_watches_rejects_when_directory_count_exceeds_the_macos_safe_limit() {
        let root = temp_dir("macos-limit-exceeded");
        for i in 0..(MACOS_WATCH_COUNT_SAFE_LIMIT + 1) {
            std::fs::create_dir_all(root.join(format!("d{i}"))).unwrap();
        }

        struct NoopHandler;
        impl EventHandler for NoopHandler {
            fn handle_event(&mut self, _event: notify::Result<notify::Event>) {}
        }
        let mut watcher = notify::recommended_watcher(NoopHandler).expect("创建 watcher 不应失败");

        let start = std::time::Instant::now();
        let result = register_watches(&mut watcher, &root, &exclude_set(&[]));
        let elapsed = start.elapsed();

        let err = result.expect_err("目录数超过安全上限时 register_watches 应该明确失败，不能静默注册一个实际收不到事件的 watcher");
        let msg = format!("{err:#}");
        assert!(msg.contains(&MACOS_WATCH_COUNT_SAFE_LIMIT.to_string()), "错误信息应该带上具体的上限数字，方便用户判断该不该调整 exclude: {msg}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "拒绝应该在真正调用 .watch() 之前发生（先数数、后注册）——如果这里耗时接近或超过几分钟，\
             说明检查被错误地挪到了 watch 循环之后，实测耗时: {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // ⚠️ 必须跟被测函数一样门控成 macOS 专属。`check_macos_watch_count_limit` 的定义带
    // `#[cfg(target_os = "macos")]`（见上方它的文档注释：这是编译期就确定的平台差异，
    // 不是运行时能探测的特征），所以在 Linux 上它根本不存在，这个测试会**编译失败**。
    // 2026-08-26 首次在 GitLab CI 的 Linux runner 上跑 `cargo test --workspace` 才暴露：
    // `error[E0425]: cannot find function check_macos_watch_count_limit in this scope`。
    // 团队三台开发机全是 mac，**本地怎么跑都不会发现**——紧挨着的上一个测试
    // （`register_watches_rejects_when_...`）是门控了的，唯独这个漏了。
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_watch_count_check_is_sufficient_at_the_safe_limit_and_insufficient_just_above_it() {
        assert_eq!(check_macos_watch_count_limit(MACOS_WATCH_COUNT_SAFE_LIMIT), MacosWatchCountCheck::Sufficient);
        assert_eq!(
            check_macos_watch_count_limit(MACOS_WATCH_COUNT_SAFE_LIMIT + 1),
            MacosWatchCountCheck::Insufficient { limit: MACOS_WATCH_COUNT_SAFE_LIMIT, required: MACOS_WATCH_COUNT_SAFE_LIMIT + 1 }
        );
    }

    /// 【Linux inotify 检查"接线"回归测试】`check_inotify_watch_limit` 写好之后有一段时间
    /// 没有被任何生产代码调用过（`docs/client/02` 早就要求了，函数也早就写好了，只是没人
    /// 调）——这次接进 `register_watches_under`，跟 macOS 的检查在同一处生效。**如实标注
    /// 这条测试能证明什么、不能证明什么**：这台开发机是 macOS，`/proc/sys/fs/inotify/
    /// max_user_watches` 不存在，`check_inotify_watch_limit` 在这台机器上永远走
    /// `NotApplicable` 分支（见 `check_inotify_watch_limit_is_not_applicable_on_this_
    /// machine`）——这条测试**不能**证明"目录数真的超过 Linux 上限时会被拒绝"（那条路径
    /// 没有 Linux 环境验证过，跟模块文档如实标注的边界一致）；它证明的是**接线本身确实
    /// 在真实调用路径里生效**：走真实 `register_watches`（不是直接调 `check_inotify_
    /// watch_limit` 这个纯函数），如果这个调用点从代码里被删掉/被注释掉，这条测试不会
    /// 因此变红——但如果 `register_watches_under` 内部对 `check_inotify_watch_limit` 的
    /// 返回值处理有 bug（比如把 `Result` 处理错了导致 panic，或者 `NotApplicable` 被
    /// 误判成需要拒绝），这条测试能抓到。
    #[test]
    fn register_watches_goes_through_the_inotify_check_without_blocking_on_this_machine() {
        let root = temp_dir("inotify-check-wiring");
        std::fs::create_dir_all(root.join("main/src")).unwrap();

        struct NoopHandler;
        impl EventHandler for NoopHandler {
            fn handle_event(&mut self, _event: notify::Result<notify::Event>) {}
        }
        let mut watcher = notify::recommended_watcher(NoopHandler).expect("创建 watcher 不应失败");

        let watched = register_watches(&mut watcher, &root, &exclude_set(&[])).expect(
            "这台机器上 check_inotify_watch_limit 应该判定 NotApplicable，不应该阻塞正常注册——\
             如果这条断言失败，说明接线把 NotApplicable 误当成了需要拒绝的情况处理",
        );
        assert!(watched.contains(&"main/src".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }
}
