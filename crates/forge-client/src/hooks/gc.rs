//! `.forge/local-actions/` 的磁盘回收（2026-09-09 追加，docs/design/28 §五附）。
//!
//! **意图**：`.forge/local-actions/<job_id>/` 底下同时并存两套互不相关的子目录——
//! `<attempt_id>/{work,result}/`（client.after 每次尝试，`journal::JournalEntry` 逐条
//! 记录、能查 status）和 `<invocation_id>/raw/`（`new_pull_id()` 生成，每次触发
//! client.after 的下载目标，**journal 里完全没有它的记录**，没有任何"这个目录状态是
//! 什么"的查询入口）。`cli::pull::run_inner` 顶部那段大注释早就写明"不允许为了省磁盘
//! 偷偷删 raw/……将来需要一次显式的清理/保留期设计"——这个模块就是那次显式设计，
//! 不是重新决定要不要删，是决定怎么删才安全。
//!
//! **两层清理，范围不对称**（这是本批的刻意取舍，不是遗漏）：
//! - **顶层**：`.forge/local-actions/*` 按目录 mtime 排序，只保留最近 K 个 job 目录；
//!   出界的**整个 job 目录**（含它底下所有 raw/attempt 子目录）删除——但删除前必须
//!   拿到该 job 的本地执行锁（[`journal::try_lock_job`]）+ 确认该 job 的 journal 里
//!   没有任何非终态记录，两条都满足才删，否则跳过不报错。这一步覆盖 raw 和 attempt
//!   两类目录，因为它们是"整个 job 不再活跃"这同一个判断的产物。
//! - **保留下来的 job 内部**：只清理 `<attempt_id>/` 这一套——每个 (on, phase) 槽保留
//!   最新的 attempt，更老的按各自的 journal 状态逐个判断（非终态跳过）后删除。
//!   **`<invocation_id>/raw/` 在被保留的 job 内部这一层不清理**——`try_lock_job` 只在
//!   client.after 真正执行时才会被持有，下载阶段这把锁是空的，如果对"热"（仍在 K 个
//!   最近之列）job 内部也按数量淘汰 raw 目录，两个并发的 `forge pull` 打同一个 job
//!   时可能会互删对方还没下载完的 raw。一个被反复 pull 的"热" job 会在 raw 这一层
//!   持续攒盘，直到它自己掉出顶层 K 才会被整体回收——这是已知的、有意接受的限制，
//!   不是这次要解决的问题（团队约定：需要更激进的清理时再补一个针对 raw 的最小保留
//!   时长/grace window 设计，不在本批范围；已评估并搁置的一版方案与搁置理由——
//!   目录 mtime 对"单个大文件仍在下载中"不是可靠信号，`stage_via_tmp` 的下载写入
//!   方式会让 `raw/` 目录 mtime 在下载刚开始不久就冻结、之后几小时不再变化——记在
//!   TODO.md 对应条目，别重新踩一遍再得出同样的结论）。
//!
//! **真删，不用 `trash`**：本仓库全局约定用 `trash` 代替 `rm`，那条规则的目的是"可
//! 撤销"；这里的目的恰恰相反——回收磁盘空间，挪进回收站等于还占着盘。判据：这次删除
//! 是为了防误删，还是为了回收？后者用真删（`std::fs::remove_dir_all`）。正因为不可
//! 撤销，[`gc_target_stays_within_root`] 这道路径守卫必须先写、且带 symlink 逃逸单测
//! ——本文件的函数顺序刻意把它排在最前面，不是随手放的。

use std::io;
use std::path::{Path, PathBuf};

use crate::config::project::{HookOn, HookPhase};
use crate::hooks::journal::{self, Journal};

/// 默认保留的最近 job 目录数——team-lead 承认这个数字没有实测支撑，是拍的。给可配置的
/// 出口（环境变量 `FORGE_LOCAL_ACTIONS_GC_KEEP`）而不是硬编码常量，让这个拍脑袋的默认值
/// 在真实用量摸出来之前不至于变成一个只能改代码才能调的硬约束。
const DEFAULT_KEEP_RECENT_JOBS: usize = 3;

/// 关闭整个 GC 的环境变量——`GC 失败不能拖垮 pull`是另一条独立约束（见 [`run_gc`] 的
/// 调用方如何处理它的返回值），这个开关管的是"要不要跑"，默认开启。
const GC_DISABLE_ENV: &str = "FORGE_LOCAL_ACTIONS_GC_DISABLE";
const GC_KEEP_ENV: &str = "FORGE_LOCAL_ACTIONS_GC_KEEP";

/// [`dir_size_bytes`]/[`dir_max_activity_mtime`] 递归遍历时，内层"每个文件"循环里
/// 检查一次取消的间隔——见这两个函数各自文档注释里"扁平目录"那段真实缺陷记录。
/// 不是"每个文件都查"（团队明确要求避免的热循环），也不是"只按目录层级查"（对一个
/// 目录里堆几万个文件的扁平结构完全没用，实测验证过），是两者之间的折中：把最坏情况
/// 下"取消信号发出到被观察到"之间不可打断的窗口，限制在最多 N 次 `metadata()` 调用。
const CANCEL_CHECK_EVERY_N_ENTRIES: usize = 512;

/// 纯函数，把"这一次内层循环迭代要不要查取消"的判断从 I/O 代码里摘出来单独测——
/// 这个条件本身有算术细节（`i > 0` 是为了不在第 0 个条目上跟外层"每个目录层级查一次"
/// 那个检查点重复；`% N == 0` 是不是真的会在第 N、2N... 个条目命中，不是"看代码就一定
/// 对"的结构属性，值得单独钉一条确定性单测，不用靠时序/并发去间接证明）。
fn is_cancel_check_tick(zero_based_index: usize) -> bool {
    zero_based_index > 0 && zero_based_index.is_multiple_of(CANCEL_CHECK_EVERY_N_ENTRIES)
}

// 🔴 2026-09-09 复核（第五轮）：`run_gc_单个job内部平铺着海量文件时_取消不会等整个
// 目录扫完才停` 这条 wall-clock 测试在 CI 上第一次跑就红了——**不是取消失效，是 CI
// 机器比本机快**：CI 实测基线 25.8ms、取消 5.7ms（快 4.5 倍，机制完全正常），但固定
// 的 5 倍安全余量（`5.7 × 5 = 28.7 > 25.8`）撑不住这么快的基线。**机器越快这条测试
// 越容易红，这是它结构上的性质，不是偶然**——正确处置是团队早就定好的预案：改成
// 确定性判据，不调余量、不 `#[ignore]`。
//
// 这个 test-only 钩子就是那个确定性判据的载体：内层 `for entry in entries` 循环
// 每处理一个条目就调用一次 [`fire_entry_hook`]，测试可以在指定计数时同步翻转
// 取消 token，之后断言"最终处理到的条目数"落在一个跟检查点间隔（
// [`CANCEL_CHECK_EVERY_N_ENTRIES`]）成比例的窄区间内——不依赖任何 wall-clock，
// 机器多快都不影响这条断言。
//
// 用线程本地存储（不是进程级全局 static）作用域隔离：`cargo test` 默认并发起多个
// 线程各跑一条测试，而这个函数调用链（测试 → `run_gc_with_options` →
// `dir_max_activity_mtime`）本身完全同步、不跨线程——测试和它触发的整条调用都在
// 同一个线程上，线程本地天然只对当前这条测试可见，不会被同时跑的其它测试互相污染，
// 不需要额外的锁或串行化。
//
// `#[cfg(not(test))]` 分支是一个空的 `#[inline(always)]` 函数——release 构建里这个
// 调用点会被内联然后整个消失，不会给生产路径带来任何开销或行为变化。
#[cfg(test)]
type EntryHookFn = Box<dyn FnMut(usize)>;

#[cfg(test)]
thread_local! {
    static ENTRY_HOOK: std::cell::RefCell<Option<EntryHookFn>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn set_entry_hook(hook: impl FnMut(usize) + 'static) {
    ENTRY_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn clear_entry_hook() {
    ENTRY_HOOK.with(|h| *h.borrow_mut() = None);
}

#[cfg(test)]
fn fire_entry_hook(zero_based_index: usize) {
    ENTRY_HOOK.with(|h| {
        if let Some(hook) = h.borrow_mut().as_mut() {
            hook(zero_based_index);
        }
    });
}

#[cfg(not(test))]
#[inline(always)]
fn fire_entry_hook(_zero_based_index: usize) {}

fn gc_enabled() -> bool {
    match std::env::var(GC_DISABLE_ENV) {
        Ok(v) => !matches!(v.trim(), "1" | "true" | "TRUE" | "yes"),
        Err(_) => true,
    }
}

fn keep_recent_jobs() -> usize {
    std::env::var(GC_KEEP_ENV).ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0).unwrap_or(DEFAULT_KEEP_RECENT_JOBS)
}

/// 只读判断——**不删除任何东西**：`target`（准备被删除的目录，已经存在于磁盘上，
/// 跟 `cli::pull::dir_creation_stays_within` 面对"可能还不存在的创建目标"不同，这里的
/// `target` 是 `read_dir` 真实枚举出来的、当下确实存在的条目）canonicalize 之后是否
/// 真的仍在 `root`（`<project_root>/.forge/local-actions/`）之下。
///
/// 复用 `dir_creation_stays_within` 同一个模式（canonicalize + `starts_with`），不是
/// 同一个函数——那个函数要处理"目标还不存在，得往上找第一个已存在的祖先"这种更复杂的
/// 情况；这里的目标已经确定存在（我们正准备删除它），直接 canonicalize 更直接，硬套
/// 那个函数的循环反而多绕一层没有意义的路。判据一致（"解析真实指向之后是否仍在根目录
/// 之下"），实现各自贴合各自的前提，不是"发明第二种检测"。
///
/// canonicalize 解析符号链接——如果 `root/<job_id>` 本身被换成一个指向工程外部的
/// 符号链接（无论是攻击构造还是别的 bug 造成），这里会如实解析出真实指向并判定"不在
/// 根目录之下"，拒绝删除。调用方必须在**即将删除之前**才调用这个函数，不要在早先
/// `read_dir` 枚举阶段就调用后把结果缓存下来用——中间的时间窗越短，TOCTOU 的余地越小。
pub(super) fn gc_target_stays_within_root(root: &Path, target: &Path) -> bool {
    let canon_root = match root.canonicalize() {
        Ok(p) => p,
        Err(_) => return false,
    };
    match target.canonicalize() {
        Ok(canon_target) => canon_target.starts_with(&canon_root),
        Err(_) => false,
    }
}

/// 一次 GC 的原始事实——`run_gc` 的调用方必须打印这个，不能只打一句"已清理"或"清理
/// 完成"。§79/§91 那一族纪律的直接应用：探针/操作的输出必须带原始事实，不能只有结论。
#[derive(Debug, Default, Clone)]
pub struct GcSummary {
    /// 顶层整体删除的 job 目录数（mtime 出界 + 锁可拿 + journal 全终态，三条都满足）。
    pub jobs_removed: usize,
    /// 保留下来的 job 内部，按 attempt 逐个删除的老 attempt 目录数。
    pub attempts_removed: usize,
    /// 实际回收的字节数——删除前用 [`dir_size_bytes`] 量过，不是估算。
    pub bytes_reclaimed: u64,
    /// 因为拿不到锁而跳过的 job 数（不算失败，是预期状态：另一个进程正在用）。
    pub jobs_skipped_locked: usize,
    /// 因为存在非终态记录而跳过的 job/attempt 数（同上，不算失败）。
    pub jobs_skipped_active: usize,
    /// 是否因为收到取消信号（`cancel.is_cancelled()`）而提前结束——`true` 时
    /// `jobs_removed`/`attempts_removed`/`bytes_reclaimed` 反映的是"已经完成的那部分"，
    /// 不是"这次调用本来该删的全部"。GC 幂等，没删完的部分留到下次自然会被处理。
    pub cancelled: bool,
}

impl GcSummary {
    fn is_noop(&self) -> bool {
        self.jobs_removed == 0 && self.attempts_removed == 0 && self.jobs_skipped_locked == 0 && self.jobs_skipped_active == 0
    }
}

/// 递归计算目录占用的字节数——只统计普通文件的 `len()`，符号链接不跟随（`symlink_metadata`
/// 拿链接本身的元数据，不会因为链接指向别处而多算或者卡死在循环链接上）。删除前调用，
/// 拿到的是"即将回收多少空间"这个原始事实，不是删完之后拍脑袋估的。
/// 🔴 2026-09-09 复核（第四轮）：递归遍历必须能被取消打断，不能等整棵树扫完——`Ok(None)`
/// 表示"扫到一半被取消了，`total` 不是一个有意义的结果，别当真实字节数用"，调用方据此
/// 停手，不是继续往下走。
///
/// 🔴 2026-09-09 复核（第四轮，追加修正）：检查点**不能只放在"每个目录层级"**——第一版
/// 只在 `while let Some(dir) = stack.pop()` 每次迭代查一次，理由是"文件数量可能远多于
/// 目录数量，放进最内层的 `for entry in entries` 循环会变成一个不必要的热循环"，这个
/// 理由本身没错，但漏想了一种真实存在的目录形状：**一个目录里直接放着成千上万个文件、
/// 不分子目录**（比如构建产物 `work/`/`result/` 目录下堆着大量资源文件，或者
/// `raw/` 下载目录本身）。这种"扁平"目录只有【一次】`stack.pop()`，内层 `for entry in
/// entries` 会把这一次弹出对应的全部文件一次性遍历完，中途完全没有机会检查取消——
/// 用一个单目录 2 万个文件的 fixture 实测验证过：只有"按目录层级查"这一种检查点时，
/// 5ms 后取消，实际耗时跟不取消的基线一样长（约 45ms），取消形同虚设。
/// 修法：内层循环改成**每处理 N 个条目查一次**（`N` 取 [`CANCEL_CHECK_EVERY_N_ENTRIES`]），
/// 不是每个文件都查——原子读本身便宜，但检查这个动作本身也不是免费的，且团队明确要求
/// 避免"每个文件都查"这种热循环写法；每 N 个查一次把最坏情况下的"不可打断窗口"限制在
/// N 次 `metadata()` 调用这个很小的量级，同时不引入热循环级别的额外开销。
fn dir_size_bytes(path: &Path, cancel: &tokio_util::sync::CancellationToken) -> io::Result<Option<u64>> {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for (i, entry) in entries.enumerate() {
            if is_cancel_check_tick(i) && cancel.is_cancelled() {
                return Ok(None);
            }
            let entry = entry?;
            let meta = entry.metadata()?; // symlink_metadata 语义：不跟随符号链接。
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    Ok(Some(total))
}

/// 一个 job 目录（`.forge/local-actions/<job_id>/`）"最近一次被真正触碰"的时间——
/// `read_dir` 返回的条目按这个排序，决定顶层 K 个"最近"是谁。
///
/// 🔴 2026-09-09 复核发现的真实缺陷：这个函数**曾经**只取目录自身的 mtime
/// （`std::fs::metadata(path)?.modified()`），理由是"目录 mtime 在直接子项被创建/
/// 删除/改名时更新，不需要递归找全部叶子文件的 mtime"——这个理由本身没错，但漏想了
/// 一种情况：`network/transport.rs::stage_via_tmp` 的下载写入方式是先在**与 dest
/// 同目录**创建一个 tmp 文件（这一步是目录内条目变化，会让目录 mtime 跳一次），此后
/// 整个下载期间只是不断往这个已存在的 tmp 文件里追加字节内容——**内容写入只更新
/// 文件自身的 mtime，不更新它所在目录的 mtime**，直到下载完成 `rename` 到 dest 那一刻
/// 目录 mtime 才会再跳一次。**结果是：一次仍在正常进行中的大文件下载（实测同步曾
/// 达 37 分钟），它的 job 目录 mtime 会在下载开始后不久就冻结、之后好几十分钟都不再
/// 变化**——如果这段时间里恰好有 K 个别的 job 被处理，这个仍在下载中的 job 会被
/// "挤出"顶层保留窗口，被判定为"该整体删除"（顶层删除时 journal 通常还是空的——
/// client.after 要等下载完成才会开始写 journal，也还没拿到本地执行锁——两道安全闸
/// 在这个时间点上都还没来得及生效）。
///
/// 修法：不看目录自身的 mtime，改成**递归找这个 job 目录下所有文件里最新的 mtime**
/// ——tmp 文件本身的 mtime 会随着每次写入持续更新，这才是"这个 job 是否还在被真正
/// 写入"的可靠信号。目录为空（理论上不会发生，job 目录至少会有一个 raw/ 或 attempt
/// 子目录）时退化用目录自身的 mtime 兜底，不返回错误。
///
/// 🔴 2026-09-09 复核（第四轮）：跟 [`dir_size_bytes`] 同理，`Ok(None)` 表示扫到一半
/// 被取消——调用方（预扫描循环）据此立刻停手，不把这次不完整的结果当真实 mtime 用。
///
/// 🔴 2026-09-09 复核（第四轮，追加修正）：检查点密度跟 [`dir_size_bytes`] 犯过同一个
/// 错误、按同一个思路修——"只按目录层级查"对一个目录里直接堆着几万个文件（不分子
/// 目录）的扁平结构完全没用，内层 `for entry in entries` 会一次性把这些文件全部处理完，
/// 中途没有任何检查点。改成每处理 [`CANCEL_CHECK_EVERY_N_ENTRIES`] 个条目查一次，
/// 详细原因见 [`dir_size_bytes`] 的文档注释，这里不重复。
fn dir_max_activity_mtime(path: &Path, cancel: &tokio_util::sync::CancellationToken) -> io::Result<Option<std::time::SystemTime>> {
    let mut latest: Option<std::time::SystemTime> = None;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for (i, entry) in entries.enumerate() {
            fire_entry_hook(i); // release 构建里内联消失，见 fire_entry_hook 文档。
            if is_cancel_check_tick(i) && cancel.is_cancelled() {
                return Ok(None);
            }
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            }
            let mtime = meta.modified()?;
            latest = Some(match latest {
                Some(current) if current >= mtime => current,
                _ => mtime,
            });
        }
    }
    match latest {
        Some(mtime) => Ok(Some(mtime)),
        None => std::fs::metadata(path)?.modified().map(Some), // 空目录兜底：用目录自身的 mtime。
    }
}

/// 该 job 的 journal 里是否存在任何"还不能确定安全"的记录——顶层整体删除一个 job
/// 目录之前的必要条件之一。**必须用 [`JournalStatus::is_unconfirmed`]，不能用
/// `!is_terminal()`**——`Unknown` 对 `is_terminal()` 是 true（恢复逻辑视角"不用再管
/// 了"），但从"删除这个目录是否安全"的角度，`Unknown` 恰恰是"试过确认但确认不了"，
/// 2026-09-09 复核发现这条曾经用 `!is_terminal()` 实现，导致 `Unknown` 状态的 attempt
/// 被当成"安全"处理（详见 `JournalStatus::is_unconfirmed` 文档，那才是权威判据）。
///
/// **注意这条检查只能保护 attempt_id 目录（journal 有记录），保护不了 raw
/// 目录（journal 完全没有记录）**——但顶层删除的判断单位是"整个 job"，只要 job 级的
/// 检查通过，这次删除本来就覆盖它底下所有子目录（raw 和 attempt 一起删或者
/// 一起不删），不存在"raw 单独逃过检查"这个问题；真正的风险窗口在别处（下载还没
/// 来得及写 journal 记录、也没拿到锁——这正是上面 `dir_max_activity_mtime` 要解决的
/// 那类场景，两道防线互补：mtime 决定"是否进入出界候选"，这条检查决定"即使出界了
/// 也不能删"，缺一不可）。
fn journal_has_non_terminal_entry(journal: &Journal) -> bool {
    journal.entries.iter().any(|e| e.status.is_unconfirmed())
}

/// journal 里的 `attempt_id` 是纯反序列化得到的 `String`，来源不受这段代码控制——
/// 本地 journal 文件可能被手工改过、损坏，也可能未来某次改动不小心把不可信输入喂给
/// 了它。在参与任何 `PathBuf::join` 之前，先校验它必须是 [`journal::Journal::
/// next_attempt_id`] 唯一的生成形状（`att_<非负整数>`），不合法就整体拒绝、连
/// `PathBuf::join` 都不参与——不做"退化成占位符"这种处理（那是
/// `hooks::isolation::safe_join` 对付"不可信但还要继续流程"输入的方式；这里的用途是
/// 删除路径，宁可什么都不删、报一条错，也不要猜一个"看起来安全"的替代路径去执行
/// 删除）。
///
/// 2026-09-09 复核发现：不做这层校验时，`attempt_id = "../job_victim"` 拼出来的路径
/// 仍然落在 `.forge/local-actions/` 总根目录之内（只是越过了当前 job 自己的边界，
/// 删到了同一个根目录下的另一个 job）——这正是这条校验存在的理由，跟下面
/// [`gc_target_stays_within_root`] 调用时把边界收紧到"当前 job 自己的目录"是两道
/// 独立的防线：这条校验让不合法的字符串**根本走不到路径拼接这一步**；边界收紧防的
/// 是"万一这条校验本身被绕过或者以后被改坏了"。
fn is_valid_attempt_id(id: &str) -> bool {
    id.strip_prefix("att_").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// 对一个**保留下来**的 job，找出每个 (on, phase) 槽里"不是最新"的 attempt——这些是
/// 候选删除对象。复用既有的 `Journal::latest_attempt`，不用正则去猜目录名是不是
/// `att_\d+` 这种格式——journal 里的 `attempt_id` 字段本来就是权威来源，直接按它枚举
/// 比反推目录名规则更不容易出错，也天然不会把 `<invocation_id>/raw/` 那种目录名
/// 误当成 attempt（它们从不出现在 journal 里，不会被这个函数考虑到）。
///
/// 这里**不做** `is_valid_attempt_id` 校验——那个校验的失败必须能被调用方
/// `eprintln!` 出来（"这个 attempt_id 长得不对，跳过"是一条值得让人看见的异常，不是
/// 悄悄从候选名单里消失），这个函数是纯查询、没有输出通道，校验放在真正准备拼路径、
/// 已经有 `eprintln!` 在手的调用点（`run_gc_with_options` 的删除循环）里做。
fn stale_attempt_ids(journal: &Journal) -> Vec<(HookOn, HookPhase, String)> {
    let mut current: std::collections::HashSet<(HookOn, HookPhase, String)> = std::collections::HashSet::new();
    let mut slots: std::collections::HashSet<(HookOn, HookPhase)> = std::collections::HashSet::new();
    for e in &journal.entries {
        slots.insert((e.on, e.phase));
    }
    for (on, phase) in slots {
        if let Some(latest) = journal.latest_attempt(on, phase) {
            current.insert((on, phase, latest.attempt_id.clone()));
        }
    }
    journal
        .entries
        .iter()
        .filter(|e| !e.status.is_unconfirmed()) // 只有确认过的终态才进候选名单，不管是不是"最新"。
        .filter(|e| !current.contains(&(e.on, e.phase, e.attempt_id.clone())))
        .map(|e| (e.on, e.phase, e.attempt_id.clone()))
        .collect()
}

/// `pull --task` 完成之后调用（成功或失败都调用——GC 是磁盘卫生，不是构建结果的一部分）。
/// **失败不传播给调用方的构建结果**：调用方应该把 `Err` 按警告处理（打印 + 继续），不能
/// 让"这次清理没跑成"变成"这次 pull 失败了"；但也不能把错误静默吞掉——这是 `Result`
/// 而不是"内部吃掉打个日志"，调用方看得见失败、决定怎么处理。
///
/// 🔴 2026-09-09 复核发现的真实缺陷（A1）：`cancel` **必须**是调用方那个仍然存活、
/// 仍然在消费 SIGINT/SIGHUP/SIGTERM 的 token——不能传一个新建的、没有任何信号会
/// 触发它的 token 进来（那样这个参数就是摆设）。根因：`tokio::signal::unix::
/// signal(...)` 一旦注册，就会把对应信号的 OS 级默认处理**替换掉、持续整个进程
/// 生命周期**，即使那个 `Signal`/它的消费者任务已经被 drop/abort——后续到达的信号
/// 会被 tokio 的全局 pending registry 接住、但没有任何东西在读它，既不会触发任何
/// 回调，也**不会**恢复成"默认动作终止进程"。旧版调用方在 `run_client_after_hook`
/// 的 `run_hook(...)` 一返回就 `watcher.abort()`，随后才轮到（同步、可能耗时很长的）
/// GC 执行——那段时间里按 Ctrl-C/关终端**毫无反应**，直到 GC 自己跑完。GC 本身是
/// 同步阻塞的 I/O（递归 `read_dir`/`remove_dir_all`），不能靠 `tokio::select!`
/// 这种只在 await 点才生效的机制去抢占；这里改成显式调用 `cancel.is_cancelled()`
/// （同步、非阻塞的查询，不是 `.cancelled()` 那个要 `.await` 的 future）——GC 天然
/// 幂等（删一半、下次接着删剩下的完全安全），提前返回不需要任何回滚。调用方职责：
/// 把消费信号的 watcher 存活期延长到 GC 也跑完之后再 abort，不能像旧版那样在 GC
/// 开始之前就把唯一的消费者杀掉。
///
/// 🔴 2026-09-09 复核（第四轮）补充检查点密度：第一版检查点只落在"每处理完一个 job /
/// 一个 attempt 之间"（`'aged_out`/`'kept` 两个循环的入口），**预扫描阶段**（为每个 job
/// 算 [`dir_max_activity_mtime`] 排序，处理一个 job 可能要递归 stat 一大批文件，不比
/// 处理一个已排好序的 job 快）当时完全没有检查点——取消得等预扫描全部跑完才第一次
/// 生效。第二版补了预扫描循环每处理一个 job 之前查一次，[`dir_max_activity_mtime`] 和
/// [`dir_size_bytes`] 这两个递归遍历函数内部也按**目录层级**（不是每个文件）各查一次。
///
/// 🔴 2026-09-09 复核（第四轮，第二次修正）：**"目录层级"这个密度本身还不够**——
/// 复核第二轮要求把耗时测试换成隔离变异，动手隔离验证时发现：一个目录里**直接平铺着**
/// 成千上万个文件、不分子目录（这正是复核点出的"真正要覆盖的场景：单个 job 有海量
/// 文件"），只有一次 `stack.pop()`，内层 `for entry in entries` 会把这次弹出对应的
/// 全部文件一次性处理完，中途没有任何检查点——实测单 job 2 万个平铺文件，5ms 后取消，
/// 耗时跟不取消的基线几乎相同（约 45ms vs 46ms），检查点形同虚设。补了第三层：内层
/// 循环每处理 [`CANCEL_CHECK_EVERY_N_ENTRIES`] 个条目查一次（不是每个文件都查），
/// 详细记录见 [`dir_size_bytes`] 文档与 `run_gc_单个job内部平铺着海量文件时_取消不会
/// 等整个目录扫完才停` 测试。用隔离变异逐个验证过：三层检查点各自单独被拿掉时，只有
/// 对应的测试会红，其余不受影响。
///
/// 🔴 **诚实边界（完整版，2026-09-09 第三次修正——之前只写了 `remove_dir_all` 那一半，
/// 漏了 `CANCEL_CHECK_EVERY_N_ENTRIES` 本身也是一个响应粒度下限）**：
///
/// **取消的响应粒度 = 最多 [`CANCEL_CHECK_EVERY_N_ENTRIES`]（512）次 `metadata()` 调用 + 一次 `std::fs::remove_dir_all`。**
/// 在本地盘（这是生产落点——`.forge/local-actions/` 就在开发机本地文件系统上）上，
/// 511 次 `metadata()` 是亚毫秒到毫秒级，完全无感；**但在网络文件系统 / 高延迟卷上，
/// 511 次慢 `metadata()` 排在取消信号后面，可能是一段可感知的延迟**——这不是理论假设，
/// 是复核明确要求诚实承认的第四种粒度形状。
///
/// **这是选定的粒度，不是缺陷。** `N=512` 是"内层循环里每个条目都查一次的热循环代价"
/// 与"取消响应性"之间的取舍点，不是拍脑袋——检查频率只占总迭代次数的 0.195%
/// （`1/512`），相对每次迭代本来就要做的 `metadata()` 系统调用可以忽略不计。
///
/// ❌ **不要宣称"任意时延下都能及时取消"**——这句话在网络 FS/高延迟卷上不成立。
/// 若将来确实需要在这类场景下更快响应取消，**正解是调小 `CANCEL_CHECK_EVERY_N_ENTRIES`
/// 这个常数，不是加别的机制**（比如不要再叠一层"每处理 M 毫秒查一次"这种基于时间的
/// 检查——那会引入额外的 `Instant::now()` 调用开销，而条目数已经是一个跟"这次遍历
/// 做了多少工作"直接相关的、更便宜的代理指标）。
///
/// 除此之外，`std::fs::remove_dir_all` 单次调用本身仍然不可打断——真正在删除一个非常
/// 大的目录（比如几百 MB、几万文件）时，取消不会在那一次调用中途生效，会等它自己
/// 删完。这是接受的限制，不打算靠自研一个可打断的递归删除去解决（标准库
/// `remove_dir_all` 依赖的 `openat` 遍历安全属性本身就是这份代码在别处依赖过的东西，
/// 自己重新实现大概率比标准库更容易出错）。
///
/// 只在这里读一次环境变量（`gc_enabled`/`keep_recent_jobs`），马上委托给
/// [`run_gc_with_options`] 做真正的编排——单测直接调用后者传显式参数，不通过环境变量
/// 间接控制。环境变量是进程级全局状态，`cargo test` 默认多线程并发跑同一进程里的全部
/// 测试，如果单测靠 `std::env::set_var` 去触发"关闭 GC"这类分支，会在无提示的情况下
/// 让并发跑的其它测试也读到这次修改，产生偶发失败——这正是本仓库自己反复记录过的那类
/// "地方对了，但我这种看法看不见它"的探针污染。
pub fn run_gc(project_root: &Path, cancel: &tokio_util::sync::CancellationToken) -> io::Result<GcSummary> {
    run_gc_with_options(project_root, gc_enabled(), keep_recent_jobs(), cancel)
}

fn run_gc_with_options(project_root: &Path, enabled: bool, keep: usize, cancel: &tokio_util::sync::CancellationToken) -> io::Result<GcSummary> {
    let mut summary = GcSummary::default();
    if !enabled {
        return Ok(summary);
    }
    let root = project_root.join(".forge").join("local-actions");
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(summary), // 从没触发过 client.after，天然没有可清理的东西。
        Err(err) => return Err(err),
    };

    let mut jobs: Vec<(String, PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue; // 这一层理论上只应该有 job_id 目录；防御性跳过任何非目录条目。
        }
        // 🔴 2026-09-09 复核（第四轮）：预扫描阶段之前完全没有取消检查——真正跑到
        // 取消检查的第一处是下面 `'aged_out` 循环入口，而那要等**全部** job 都被
        // `dir_max_activity_mtime` 递归 stat 完、排序完成之后才轮得到。一个 job 内部
        // 文件数可能很多（远比"处理一个 job"本身慢），所以这里每处理一个 job 之前
        // 先查一次；`dir_max_activity_mtime` 自己也在内部按目录层级查（见其文档），
        // 两处合起来才覆盖"预扫描本身也可能很慢"这件事。取消发生在预扫描期间时，
        // 这次调用还没做任何删除决定（`jobs` 里已收集的部分也不完整、不能拿去排序
        // 决定谁该被淘汰），直接原样返回，跟其它取消分支一样是幂等的提前返回。
        if cancel.is_cancelled() {
            summary.cancelled = true;
            return Ok(summary);
        }
        let path = entry.path();
        let Some(mtime) = dir_max_activity_mtime(&path, cancel)? else {
            // 取消发生在扫【这一个】job 内部（`dir_max_activity_mtime` 自己按目录
            // 层级检查后返回的 `None`）——同样立刻停手，不把这次不完整的 mtime
            // 当真实结果用。
            summary.cancelled = true;
            return Ok(summary);
        };
        let job_id = entry.file_name().to_string_lossy().into_owned();
        jobs.push((job_id, path, mtime));
    }
    jobs.sort_by_key(|b| std::cmp::Reverse(b.2)); // mtime 降序——最近的排最前面。

    let (kept, aged_out) = if jobs.len() > keep { jobs.split_at(keep) } else { (jobs.as_slice(), &[][..]) };

    // 顶层：出界的 job 整体删除（锁 + 非终态检查兜底）。
    'aged_out: for (job_id, path, _mtime) in aged_out {
        // 每处理一个 job 之前先检查取消——GC 是幂等的，提前返回不需要任何回滚，
        // 剩下没处理的 job 留到下一次 GC 自然会被重新考虑。
        if cancel.is_cancelled() {
            summary.cancelled = true;
            break 'aged_out;
        }
        let Some(_lock) = journal::try_lock_job(project_root, job_id)? else {
            summary.jobs_skipped_locked += 1;
            eprintln!("· GC 跳过 job {job_id}（另一个进程正持有本地执行锁）");
            continue;
        };
        let journal = Journal::load(project_root, job_id)?;
        if journal_has_non_terminal_entry(&journal) {
            summary.jobs_skipped_active += 1;
            eprintln!("· GC 跳过 job {job_id}（存在未确认终态的 client.after 记录，可能仍在被使用）");
            continue;
        }
        if !gc_target_stays_within_root(&root, path) {
            // 不应该发生（`path` 来自这次 `read_dir` 自己枚举 `root` 得到的条目），
            // 但路径安全检查不能因为"理论上不会发生"就省略——真正发生 symlink 逃逸时
            // 必须在这里被拦住，不是靠"正常情况下不会走到这条分支"这种信念。
            eprintln!("⚠ GC 拒绝删除 {}（canonicalize 之后不在 .forge/local-actions/ 之下，可能是符号链接逃逸）", path.display());
            continue;
        }
        let Some(size) = dir_size_bytes(path, cancel)? else {
            // 计算这个即将被删除的 job 目录大小时被取消——还没执行任何 `remove_dir_all`，
            // 直接停手，这个 job 留给下一次 GC；跟其它取消分支一样不需要回滚。
            summary.cancelled = true;
            break 'aged_out;
        };
        eprintln!("· GC 删除 job 目录 {}（{} 字节）", path.display(), size);
        std::fs::remove_dir_all(path)?;
        summary.jobs_removed += 1;
        summary.bytes_reclaimed += size;
    }

    // 保留下来的 job 内部：只清理 attempt_id 目录，raw 目录不动（见文件头注释）。
    'kept: for (job_id, _path, _mtime) in kept {
        if summary.cancelled || cancel.is_cancelled() {
            summary.cancelled = true;
            break 'kept;
        }
        let journal = Journal::load(project_root, job_id)?;
        let stale = stale_attempt_ids(&journal);
        if stale.is_empty() {
            continue;
        }
        let Some(_lock) = journal::try_lock_job(project_root, job_id)? else {
            summary.jobs_skipped_locked += 1;
            eprintln!("· GC 跳过 job {job_id} 内部的老 attempt 清理（另一个进程正持有本地执行锁）");
            continue;
        };
        for (_on, _phase, attempt_id) in stale {
            // 每处理一个 attempt 之前也检查一次——顶层按 job 为粒度，这里再按 attempt
            // 为粒度，两个粒度都要覆盖，团队要求写得很明确。
            if cancel.is_cancelled() {
                summary.cancelled = true;
                break 'kept;
            }
            if !is_valid_attempt_id(&attempt_id) {
                eprintln!(
                    "⚠ GC 拒绝处理 job {job_id} 的 attempt_id {attempt_id:?}（不是 att_<数字> 的合法形状，可能是本地 journal 文件被改动或损坏）——为安全起见跳过，不参与任何路径拼接"
                );
                continue;
            }
            let dir = crate::hooks::isolation::isolation_root(project_root, job_id, &attempt_id);
            if !dir.exists() {
                continue; // journal 有记录但目录已经不在了（比如之前手动清理过）——不是错误。
            }
            // 边界收紧到"当前 job 自己的目录"，不是整个 .forge/local-actions/ 根——
            // `attempt_id` 是不可信输入，`isolation_root` 对它不做任何校验就直接
            // `PathBuf::join`；如果只检查"仍在总根目录之内"，`attempt_id =
            // "../job_victim"` 这种值会被放行（它没有逃出总根目录，只是越过了这个
            // job 自己的边界，删到了同一个根目录下的另一个 job）。上面的
            // `is_valid_attempt_id` 已经先挡了一层，这里再收紧边界是第二层独立防线
            // ——不依赖"校验一定生效"这个假设。
            let job_root = root.join(job_id);
            if !gc_target_stays_within_root(&job_root, &dir) {
                eprintln!("⚠ GC 拒绝删除 {}（canonicalize 之后不在 job {job_id} 自己的目录之下，可能是路径逃逸）", dir.display());
                continue;
            }
            let Some(size) = dir_size_bytes(&dir, cancel)? else {
                // 同上：计算大小时被取消，还没删就停手，留给下一次 GC。
                summary.cancelled = true;
                break 'kept;
            };
            eprintln!("· GC 删除老 attempt 目录 {}（{} 字节）", dir.display(), size);
            std::fs::remove_dir_all(&dir)?;
            summary.attempts_removed += 1;
            summary.bytes_reclaimed += size;
        }
    }

    if summary.cancelled {
        eprintln!(
            "· GC 收到取消信号，提前结束（已删除 {} 个 job 目录 + {} 个老 attempt 目录，回收 {} 字节；剩下的留到下次 GC 处理，安全——GC 是幂等的）",
            summary.jobs_removed, summary.attempts_removed, summary.bytes_reclaimed
        );
    } else if !summary.is_noop() {
        eprintln!(
            "· GC 汇总：删除 {} 个 job 目录 + {} 个老 attempt 目录，回收 {} 字节；跳过 {} 个（锁占用）+ {} 个（存在活跃记录）",
            summary.jobs_removed, summary.attempts_removed, summary.bytes_reclaimed, summary.jobs_skipped_locked, summary.jobs_skipped_active
        );
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::journal::{ArtifactDigestEntry, JournalEntry, JournalStatus};

    fn temp_project_root(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-hooks-gc-test-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_attempt_dir(project_root: &Path, job_id: &str, attempt_id: &str, payload: &[u8]) -> PathBuf {
        let dir = crate::hooks::isolation::isolation_root(project_root, job_id, attempt_id);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        std::fs::write(dir.join("work").join("app.apk"), payload).unwrap();
        dir
    }

    fn write_raw_dir(project_root: &Path, job_id: &str, invocation_id: &str, payload: &[u8]) -> PathBuf {
        let dir = crate::hooks::isolation::isolation_root(project_root, job_id, invocation_id).join("raw");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.apk"), payload).unwrap();
        dir
    }

    fn seed_entry(job_id: &str, attempt_id: &str, status: JournalStatus, project_root: &Path) {
        let mut journal = Journal::load(project_root, job_id).unwrap();
        journal.upsert(JournalEntry {
            on: HookOn::Client,
            phase: HookPhase::After,
            attempt_id: attempt_id.to_string(),
            status,
            plan_digest: "sha256:test".into(),
            frozen_spec: None,
            artifact_digests: vec![ArtifactDigestEntry { relative_path: "app.apk".into(), digest: Some("sha256:aaa".into()) }],
            steps: vec![],
            created_at_ms: 1000,
            updated_at_ms: 1000,
        });
        journal.save(project_root, job_id).unwrap();
    }

    // ============ 路径安全守卫——按要求最先写，且带 symlink 逃逸构造 ============

    #[test]
    fn gc_target_stays_within_root_普通子目录判定为安全() {
        let root = temp_project_root("safe-plain");
        let target = root.join("job_x").join("att_1");
        std::fs::create_dir_all(&target).unwrap();
        assert!(gc_target_stays_within_root(&root, &target));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn gc_target_stays_within_root_symlink逃逸到根目录外部时拒绝() {
        let base = temp_project_root("escape-base");
        let root = base.join("local-actions");
        std::fs::create_dir_all(&root).unwrap();
        let outside = base.join("outside-secret");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("do-not-delete-me"), b"precious").unwrap();

        // 构造攻击：root 下的 "job_evil" 本身是一个指向 root 之外的符号链接。
        let evil_link = root.join("job_evil");
        std::os::unix::fs::symlink(&outside, &evil_link).unwrap();

        assert!(!gc_target_stays_within_root(&root, &evil_link), "指向根目录之外的符号链接必须被拒绝，不能被当成安全的删除目标");
        assert!(outside.join("do-not-delete-me").exists(), "反证：如果守卫失效，这份文件会在后续删除逻辑里被误删——这里只验证守卫本身，不调用删除");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn gc_target_stays_within_root_root自身是symlink时按canonicalize后的root判定_接受() {
        // 比上一条更隐蔽的构造：不是 job 级子目录是链接，是 `.forge/local-actions` 这个
        // 根目录本身被换成了指向别处的链接（比如误配置、或者上层某个 bug）。
        let base = temp_project_root("escape-root");
        let outside = base.join("outside-secret");
        std::fs::create_dir_all(&outside).unwrap();
        let root_link = base.join("local-actions");
        std::os::unix::fs::symlink(&outside, &root_link).unwrap();
        let target = outside.join("job_x");
        std::fs::create_dir_all(&target).unwrap();

        // `root` canonicalize 之后会解析成 `outside`，`target` 也在 `outside` 之下——
        // 这种情况下"仍在 root 之下"在字面上是真的（因为 root 自己就是那个链接），
        // 这条测试确认这不会导致误判成"安全"之外的其它坏结果（这里 target 确实物理上
        // 在 canonicalize 后的 root 里，属于设计上可接受的边界：这个函数只保证"不会
        // 逃出 canonicalize(root) 之外"，不负责判断 root 本身有没有被错误配置——那是
        // 调用方在别处的责任，不是这个函数的职责范围，如实测出这条边界而不是回避它）。
        assert!(gc_target_stays_within_root(&root_link, &target));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gc_target_stays_within_root_target不存在时拒绝() {
        let root = temp_project_root("nonexistent");
        let target = root.join("job_missing").join("att_1");
        assert!(!gc_target_stays_within_root(&root, &target), "target 必须真实存在才能 canonicalize——不存在按不安全处理，不是默认放行");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ============ dir_size_bytes ============

    #[test]
    fn dir_size_bytes_递归统计所有文件不含目录本身() {
        let root = temp_project_root("size");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a").join("x.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(root.join("a/b").join("y.bin"), vec![0u8; 250]).unwrap();
        assert_eq!(dir_size_bytes(&root, &tokio_util::sync::CancellationToken::new()).unwrap().unwrap(), 350);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09：复核只点名了 `dir_max_activity_mtime` 缺 symlink fixture，顺手补一条
    /// 同类的给 `dir_size_bytes`（不是这轮复核要求的范围，是同一份代码里同一个模式的
    /// 姊妹函数，两者共用"`entry.metadata()` 不跟随符号链接"这同一条判断依据，一并补上
    /// 避免下一轮又被单独点出来）——如果实现被改成跟随符号链接，符号链接指向的外部
    /// 文件的字节数会被计入这个 job 的"占用空间"，虚报删除前的回收字节数。
    #[cfg(unix)]
    #[test]
    fn dir_size_bytes_不跟随符号链接_不统计链接目标的字节数() {
        let root = temp_project_root("size-symlink-fixture");
        std::fs::create_dir_all(root.join("job_x")).unwrap();
        std::fs::write(root.join("job_x").join("real.bin"), vec![0u8; 10]).unwrap();
        let external = root.join("external-huge.bin");
        std::fs::write(&external, vec![0u8; 99_999]).unwrap(); // 远大于真实文件，跟随了就一眼看出来。
        let link = root.join("job_x").join("link-to-external");
        std::os::unix::fs::symlink(&external, &link).unwrap();

        // 符号链接本身在 `lstat` 语义下也"有大小"——是它存的目标路径字符串的字节数
        // （不是目标文件的字节数），这条测试第一次实测才发现：不能想当然假设"不跟随
        // 符号链接"就等于"这个条目贡献 0 字节"，把符号链接自身的 `len()` 也如实算进
        // 预期值，不是拍一个整数上去。
        let link_own_len = std::fs::symlink_metadata(&link).unwrap().len();
        let expected = 10 + link_own_len;

        let result = dir_size_bytes(&root.join("job_x"), &tokio_util::sync::CancellationToken::new()).unwrap().unwrap();
        assert_eq!(result, expected, "应该是真实文件 10 字节 + 符号链接自身（lstat 语义）的大小，不能是 99999（那才是跟随了链接、读取了目标文件内容的证据）");
        assert!(result < 99_999, "不能把符号链接指向的外部文件字节数算进来——这才是这条测试真正要守住的属性");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核（第四轮）：单独钉住 `dir_size_bytes` 内部"每个目录层级查一次
    /// 取消"这个机制本身——传一个已经取消的 token，哪怕目录里确实有文件，也必须
    /// 立刻拿到 `Ok(None)`，不遍历、不返回任何字节数。这条只测函数自己的行为，跟
    /// `run_gc_with_options` 层面"取消发生在预扫描期间"的耗时对比测试是两个不同的
    /// 判别维度：这里是确定性的（不依赖时序/线程调度），后者才是证明"检查点密集到
    /// 真的能在大目录扫描中途生效"。
    #[test]
    fn dir_size_bytes_已取消的token直接返回none_不遍历任何文件() {
        let root = temp_project_root("size-precancelled");
        std::fs::create_dir_all(root.join("job_x")).unwrap();
        std::fs::write(root.join("job_x").join("a.bin"), vec![0u8; 10]).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let result = dir_size_bytes(&root.join("job_x"), &cancel).unwrap();
        assert_eq!(result, None, "已取消的 token 传进去，必须立刻返回 None，不是遍历完再返回一个字节数");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核发现的真实缺陷（②）：`dir_max_activity_mtime`（原 `dir_mtime`）
    /// 必须取"目录下所有文件里最新的 mtime"，不能只取目录自身的 mtime——否则一个
    /// 仍在被持续写入内容（不新建/删除子项）的大文件下载，会因为目录自身 mtime 早已
    /// 冻结而被误判成"已经很久没有活动"。这条测试直接构造这个精确场景：人为把目录
    /// 自身的 mtime 拨到 1 小时前，但让目录里的文件保持"刚刚写过"——模拟"tmp 文件
    /// 创建之后，只追加内容，从不新建/删除目录项"的真实下载写入模式。
    #[test]
    fn dir_max_activity_mtime_取文件里最新的一个_不被目录自身冻结的mtime掩盖() {
        let root = temp_project_root("max-activity-mtime");
        let dir = root.join("job_downloading");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".app.apk.tmp12345-0");
        std::fs::write(&file, b"partial bytes still being written").unwrap();

        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::open(&dir).unwrap().set_modified(long_ago).unwrap();

        // 反证前提：目录自身的 mtime 确实被拨到了一小时前，文件自己的 mtime 确实比它新
        // ——不满足这两条，下面的断言就测不到这条函数自称解决的问题。
        let dir_own_mtime = std::fs::metadata(&dir).unwrap().modified().unwrap();
        let file_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert!(dir_own_mtime <= long_ago + std::time::Duration::from_secs(2), "反证前提：目录自身 mtime 必须真的被拨到很久以前");
        assert!(file_mtime > dir_own_mtime, "反证前提：文件的 mtime 必须比目录自身的 mtime 新，否则这条测试没有测到它自称测的东西");

        let result = dir_max_activity_mtime(&dir, &tokio_util::sync::CancellationToken::new()).unwrap().unwrap();
        assert_eq!(result, file_mtime, "必须返回文件的 mtime（更新、更近），不能返回目录自身那个被冻结在一小时前的 mtime");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_max_activity_mtime_空目录退化用目录自身mtime兜底() {
        let root = temp_project_root("max-activity-mtime-empty");
        let dir = root.join("empty_job");
        std::fs::create_dir_all(&dir).unwrap();
        let dir_own_mtime = std::fs::metadata(&dir).unwrap().modified().unwrap();
        assert_eq!(dir_max_activity_mtime(&dir, &tokio_util::sync::CancellationToken::new()).unwrap().unwrap(), dir_own_mtime);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核（A4 缺口①）：`dir_max_activity_mtime` 用的是 `DirEntry::metadata()`
    /// （`lstat` 语义，不跟随符号链接——Rust std `fs.rs` 对 `DirEntry::metadata` 的文档
    /// 原话："在大多数平台上这个函数不需要额外的系统调用……在符号链接的情况下，
    /// 元数据是链接本身的元数据，不是它指向的文件的元数据"），跟 `dir_size_bytes` 同一份
    /// 判断依据。**实现是对的，但之前没有测试钉住这一点**——以后有人把它顺手改成
    /// `std::fs::metadata(entry.path())`（那个是自由函数，跟随符号链接）不会有任何东西
    /// 报错，只是安静地开始读取链接目标的 mtime。这条测试构造一个指向"10 年后"的外部
    /// 符号链接，如果实现被改成跟随符号链接，这条测试会读到那个假的未来时间戳、
    /// 断言失败。
    #[cfg(unix)]
    #[test]
    fn dir_max_activity_mtime_不跟随符号链接_不读取链接目标的mtime() {
        let root = temp_project_root("mtime-symlink-fixture");
        let dir = root.join("job_x");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("real.bin"), b"data").unwrap();
        let real_mtime = std::fs::metadata(dir.join("real.bin")).unwrap().modified().unwrap();

        // 外部一个 mtime 被拨到 10 年后的文件——如果实现跟随了符号链接，这个假的
        // 未来时间戳会被读出来，让这个 job 看起来"极其活跃"，篡改顶层淘汰排序。
        let external = root.join("external-target.bin");
        std::fs::write(&external, b"future").unwrap();
        let far_future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600 * 24 * 3650);
        std::fs::File::open(&external).unwrap().set_modified(far_future).unwrap();
        std::os::unix::fs::symlink(&external, dir.join("link-to-external")).unwrap();

        let result = dir_max_activity_mtime(&dir, &tokio_util::sync::CancellationToken::new()).unwrap().unwrap();
        assert!(
            result <= real_mtime + std::time::Duration::from_secs(2),
            "不能跟随符号链接读取目标的 mtime——结果必须来自目录里的真实文件，不能是链接指向的 10 年后时间戳（实测 result={result:?}, real_mtime={real_mtime:?}）"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核（第四轮）：`dir_max_activity_mtime` 版本的同一条确定性检查——
    /// 已取消的 token 必须立刻拿到 `Ok(None)`，不读取任何文件的 mtime。
    #[test]
    fn dir_max_activity_mtime_已取消的token直接返回none_不遍历任何文件() {
        let root = temp_project_root("mtime-precancelled");
        let dir = root.join("job_x");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.bin"), b"x").unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let result = dir_max_activity_mtime(&dir, &cancel).unwrap();
        assert_eq!(result, None, "已取消的 token 传进去，必须立刻返回 None，不是遍历完再返回一个 mtime");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ============ is_valid_attempt_id ============

    #[test]
    fn is_valid_attempt_id_接受合法的att下划线数字形状() {
        assert!(is_valid_attempt_id("att_1"));
        assert!(is_valid_attempt_id("att_42"));
        assert!(is_valid_attempt_id("att_0"));
        assert!(is_valid_attempt_id("att_999999"));
    }

    #[test]
    fn is_valid_attempt_id_拒绝任何不是这个形状的值() {
        assert!(!is_valid_attempt_id(""), "空字符串必须拒绝");
        assert!(!is_valid_attempt_id("att_"), "没有数字部分必须拒绝");
        assert!(!is_valid_attempt_id("att_abc"), "非数字必须拒绝");
        assert!(!is_valid_attempt_id("att_1x"), "数字后面混了别的字符必须拒绝");
        assert!(!is_valid_attempt_id("../job_victim"), "路径逃逸构造必须拒绝——这是 2026-09-09 复核发现的真实攻击形状");
        assert!(!is_valid_attempt_id("att_1/../job_victim"), "即使前缀看起来合法，只要整体不是纯粹的 att_<数字>，也必须拒绝");
        assert!(!is_valid_attempt_id("ATT_1"), "大小写必须精确匹配 next_attempt_id 的实际生成形状，不做大小写宽容");
        assert!(!is_valid_attempt_id("att_-1"), "负数不是 next_attempt_id 会生成的形状，必须拒绝");
        assert!(!is_valid_attempt_id("attempt_1"), "前缀必须精确是 att_，不是任何看起来相似的前缀");
    }

    // ============ run_gc 编排——验收表 ============

    #[test]
    fn run_gc_关闭开关时不删除任何东西() {
        let root = temp_project_root("disabled");
        write_raw_dir(&root, "job_a", "pll_1_1000", b"x");

        // 直接传 `enabled=false` 给底层编排函数，不经过环境变量——见 `run_gc_with_options`
        // 文档：环境变量是进程级状态，`cargo test` 并发跑测试时通过 `set_var` 触发这类
        // 分支会污染同一进程里其它并发测试的行为。
        let summary = run_gc_with_options(&root, false, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_removed, 0);
        assert_eq!(summary.attempts_removed, 0);
        assert!(root.join(".forge/local-actions/job_a/pll_1_1000/raw/app.apk").exists(), "关闭开关时，任何东西都不该被删除，包括本该出界的目录");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_gc_目录不存在时是无操作不是错误() {
        let root = temp_project_root("missing-root");
        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_removed, 0);
        assert_eq!(summary.attempts_removed, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ============ 2026-09-09 复核（A1）：GC 必须能被取消，且是幂等的提前返回 ============

    /// 最简单、确定性的一格：token 在调用之前就已经是取消状态——GC 不该处理任何一个
    /// job（不需要真的先跑一部分再停，这条只验证"入口就检查"这个最基本的属性）。
    #[test]
    fn run_gc_传入已取消的token时提前返回_不处理任何job() {
        let root = temp_project_root("pre-cancelled");
        for i in 0..5 {
            write_raw_dir(&root, &format!("job_{i}"), &format!("pll_{i}"), b"x");
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();

        let summary = run_gc_with_options(&root, true, 0, &cancel).unwrap();
        assert!(summary.cancelled, "summary 必须如实反映这是因为取消而结束，不是正常跑完");
        assert_eq!(summary.jobs_removed, 0);
        let remaining = std::fs::read_dir(root.join(".forge/local-actions")).unwrap().count();
        assert_eq!(remaining, 5, "已取消的 token 传进去，5 个 job 目录应该原封不动");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 更贴近真实场景的一格：GC **运行期间**被另一个并发执行体取消（真实 OS 线程，
    /// 不依赖 tokio 运行时——这条测试直接验证"检查点密集到能被中途打断"这个属性本身，
    /// 不依赖真实信号投递的具体时序，那部分由 `cli::pull` 里 watcher 与 `cancel` 共享
    /// 同一个 token 来保证，已经在真实信号探针里验证过）。造足够多的 job（1000 个），
    /// 让顶层循环有很多次迭代可走；几毫秒后从另一个线程调用 `cancel.cancel()`——如果
    /// 检查点真的够密集，GC 必须在处理完全部 1000 个之前就停下。
    #[test]
    fn run_gc_运行期间被另一个线程取消_提前停止不会处理全部job() {
        let root = temp_project_root("mid-run-cancel");
        let n = 1000;
        for i in 0..n {
            write_raw_dir(&root, &format!("job_{i:04}"), &format!("pll_{i}"), b"x");
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_for_thread = cancel.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(3));
            cancel_for_thread.cancel();
        });

        let summary = run_gc_with_options(&root, true, 0, &cancel).unwrap();
        handle.join().unwrap();

        assert!(summary.cancelled, "取消确实发生过，summary 必须如实反映");
        let remaining = std::fs::read_dir(root.join(".forge/local-actions")).unwrap().count();
        assert!(remaining > 0, "{n} 个 job、keep=0，如果检查点生效，不可能全部被处理/删除");
        assert!((summary.jobs_removed as usize) < n, "检查点生效时，处理个数必须明显少于总数 {n}，实际处理了 {}（如果这条断言失败，最可能是检查点被拿掉了，不是机器太快）", summary.jobs_removed);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ============ 2026-09-09 复核（第三轮，A1 唯一阻塞项）：把"依赖多线程运行时"这个
    // 前提本身消除掉，不是靠注释守卫它 ============
    //
    // `cli::pull` 里真实的调用方式是：GC 放进 `tokio::task::spawn_blocking`，调用方
    // `.await` 这个 handle。`spawn_blocking` 用的是 tokio 运行时级别的 blocking 线程池，
    // 两种 flavor（`current_thread`/`multi_thread`）下都存在——`.await` 那一刻当前任务
    // 把控制权交还给执行器，即使只有一个线程，那个线程也能继续去轮询别的任务（比如
    // `watcher`），不需要"另一个 worker 线程"这个前提。下面两条测试直接搬这个真实调用
    // 形状进 `#[tokio::test(flavor = "current_thread")]`：第一条证明"这样做确实有效"，
    // 第二条（对照组）证明"不这样做、直接同步调用会怎样"——后者存在的意义是让第一条
    // 测试的判别力可信：如果只写第一条，没人知道它是不是"反正 GC 很快、还没来得及暴露
    // 问题"这种偶然通过。

    /// `current_thread` 运行时 + `spawn_blocking` 包裹 GC + 另一个并发 async 任务
    /// （模拟 `watcher`）取消——必须仍然能提前停止，不是全部处理完才返回。
    #[tokio::test(flavor = "current_thread")]
    async fn run_gc_在current_thread运行时下用spawn_blocking包裹时仍能被并发的async任务取消() {
        let root = temp_project_root("current-thread-spawn-blocking-cancel");
        let n = 1000;
        for i in 0..n {
            write_raw_dir(&root, &format!("job_{i:04}"), &format!("pll_{i}"), b"x");
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_for_watcher = cancel.clone();

        // 模拟 `cli::pull` 里真实的 watcher 任务：一个独立的 tokio 任务，短暂延迟后
        // 翻转 token——不是 `std::thread::spawn`（那个不需要运行时配合就能跑，测不出
        // "async 任务能不能在 current_thread 下跟 spawn_blocking 并发"这件事本身）。
        let watcher = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            cancel_for_watcher.cancel();
        });

        let gc_root = root.clone();
        let gc_cancel = cancel.clone();
        let summary = tokio::task::spawn_blocking(move || run_gc_with_options(&gc_root, true, 0, &gc_cancel))
            .await
            .expect("GC 任务不应该 panic")
            .expect("GC 本身不应该返回错误");
        watcher.await.expect("watcher 任务不应该 panic");

        assert!(summary.cancelled, "取消确实发生过，summary 必须如实反映");
        let remaining = std::fs::read_dir(root.join(".forge/local-actions")).unwrap().count();
        assert!(remaining > 0, "{n} 个 job，current_thread + spawn_blocking 组合下取消检查如果生效，不可能全部被处理");
        assert!((summary.jobs_removed as usize) < n, "处理个数必须明显少于总数 {n}，实际处理了 {}", summary.jobs_removed);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 对照组（不是要修的场景，是证明上一条测试有判别力的反证）：同样 `current_thread`
    /// 运行时，但**不用 `spawn_blocking`**、直接同步调用 `run_gc_with_options`——这正是
    /// A1 最初的缺陷形状。当前任务本身就是 `current_thread` 运行时上唯一的线程，直接
    /// 同步跑 GC 会独占这个线程直到返回，`watcher` 任务根本没有机会被调度、永远没机会
    /// 执行 `cancel.cancel()`——`is_cancelled()` 在整个 GC 期间只能看到 `false`，
    /// 1000 个全部会被处理完。这条测试断言的是"确实全部处理完"，跟上一条方向相反，
    /// 用来证明：如果有人把 `cli::pull` 里的 `spawn_blocking` 包装去掉，
    /// 上一条测试不是"侥幸通过"，是真的会检测到问题。
    #[tokio::test(flavor = "current_thread")]
    async fn 反证_不用spawn_blocking时_current_thread运行时下watcher任务没有机会跑_取消形同虚设() {
        let root = temp_project_root("current-thread-no-spawn-blocking-control");
        let n = 1000;
        for i in 0..n {
            write_raw_dir(&root, &format!("job_{i:04}"), &format!("pll_{i}"), b"x");
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_for_watcher = cancel.clone();
        let watcher = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            cancel_for_watcher.cancel();
        });

        // 直接同步调用，不经过 spawn_blocking——独占当前（唯一的）线程，watcher 调度
        // 不到，即使它已经在任务队列里排队等着执行 `cancel()`。
        let summary = run_gc_with_options(&root, true, 0, &cancel).unwrap();
        watcher.await.expect("watcher 任务不应该 panic（此时 GC 已经跑完，轮到它了）");

        assert!(!summary.cancelled, "对照组：不用 spawn_blocking 时，watcher 在 GC 跑完之前没有机会执行，GC 应该是正常跑完、不是被取消——如果这里是 true，说明 current_thread 运行时的调度行为跟这条测试的假设不一致，需要重新核实");
        assert_eq!(summary.jobs_removed as usize, n, "对照组：watcher 没机会跑，1000 个 job 应该全部被正常处理完——这正是 A1 最初缺陷的形状，也是上一条测试要防住的东西");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ============ 2026-09-09 复核（第四轮，第二次修正）：检查点覆盖"扁平大目录" ============
    //
    // 第一次交付时的耗时测试（300 个小 job × 40 文件/job）被复核指出两个问题：① 变异测试
    // 把预扫描外层检查和 `dir_max_activity_mtime` 内层检查一起删才会红，没有单独证明是
    // 哪一个在起作用；② wall-clock 判据在 CI 上可能偶发抖动。原计划是照复核的方案补一条
    // "预先取消 token、断言零扫描"的确定性测试（T1）去单独隔离外层检查。
    //
    // 🔴 **动手前先做了这件事，结果推翻了原计划**：用"外层检查单独删、内层检查保留"和
    // "内层检查单独删、外层检查保留"两种隔离变异分别实测，发现"预先取消 token"这种测法
    // 对这两个检查点根本没有隔离力——**外层检查（在 `run_gc_with_options` 里，调用
    // `dir_max_activity_mtime` 之前）和内层检查（在 `dir_max_activity_mtime` 的
    // `while let Some(dir) = stack.pop()` 顶部，读取任何文件之前）在"token 从一开始就是
    // 取消状态"这个场景下，检查的是完全相同的时间点**——去掉任何一个，另一个都会在完全
    // 相同的位置立刻拦下，T1 测不出任何差异。
    //
    // 🔴 **顺着这个思路继续实测，发现了一个更重要的问题：这两个检查点合起来，对"一个目录
    // 里直接堆着几万个文件、不分子目录"这种扁平结构完全没有保护**。原因：外层检查只在
    // "换到下一个 job"时触发一次；内层检查只在"换到下一个目录层级"（`stack.pop()`）时
    // 触发一次——而一个扁平目录只有一次 `stack.pop()`，内层 `for entry in entries` 会把
    // 这次弹出对应的全部文件一次性遍历完，中途没有任何检查点。实测：单个 job、20000 个
    // 平铺文件，5ms 后取消，**只有这两个检查点时耗时约 45ms，跟不取消的基线（约 46ms）
    // 几乎相同**——取消形同虚设。这正是复核原话点出的"真正要覆盖的场景是『单个 job 有
    // 海量文件』"，只是当时被归类成"耗时测试证明力不够"，实际是**实现本身就没盖住这个
    // 场景**，光删测试解决不了。
    //
    // 修法：给 [`dir_size_bytes`]/[`dir_max_activity_mtime`] 的内层 `for entry in
    // entries` 循环加第三个检查点——每处理 [`CANCEL_CHECK_EVERY_N_ENTRIES`] 个条目查一次
    // （通过 [`is_cancel_check_tick`] 这个抽出来的纯函数），不是"每个文件都查"（团队
    // 明确要求避免的热循环）。下面两类测试分别覆盖两个不同的判别维度：

    /// `is_cancel_check_tick` 的算术边界——**确定性、不依赖任何时序/并发**，专门盯住
    /// "第 N 轮真的会命中、不多不少"这个容易出 off-by-one 的细节。
    #[test]
    fn is_cancel_check_tick_边界值() {
        assert!(!is_cancel_check_tick(0), "第 0 个条目不该查——跟外层/中层检查点重复");
        assert!(!is_cancel_check_tick(1));
        assert!(!is_cancel_check_tick(CANCEL_CHECK_EVERY_N_ENTRIES - 1));
        assert!(is_cancel_check_tick(CANCEL_CHECK_EVERY_N_ENTRIES), "第 N 个条目必须命中");
        assert!(!is_cancel_check_tick(CANCEL_CHECK_EVERY_N_ENTRIES + 1));
        assert!(is_cancel_check_tick(CANCEL_CHECK_EVERY_N_ENTRIES * 2), "第 2N 个条目也要命中，不是只有第一次有效");
    }

    /// 🔴 2026-09-09 复核（第五轮，取代原 wall-clock 版本）：单个 job、内部平铺文件
    /// （不分子目录，直接对应"真正要覆盖的场景：单个 job 有海量文件"）——检查点真的
    /// 接进了热循环、真的会在真实文件系统扫描的中途生效这件事，光看代码位置证明不了，
    /// 需要真实跑一遍才能验证，但**验证的手段不必是 wall-clock**。
    ///
    /// **原版用 5ms 后台线程取消 + 断言"取消耗时 × 5 < 基线耗时"，CI 上第一次跑就红**：
    /// CI 实测基线 25.8ms、取消 5.7ms（快 4.5 倍，机制完全正常），但固定 5 倍余量撑不住
    /// 这么快的基线——机器越快这条测试越容易红，这是它结构上的性质，不是这次的偶然。
    /// 团队定下的处置是换成确定性判据，不调余量、不 `#[ignore]`（一条大家习惯忽略的
    /// 偶发红，比没有这条测试更糟）。
    ///
    /// 现在用 [`set_entry_hook`] 精确控制"处理到第几个条目时触发取消"，断言"最终处理
    /// 到的条目数"落在一个跟检查点间隔（[`CANCEL_CHECK_EVERY_N_ENTRIES`]）成比例的窄
    /// 区间内——不依赖任何 wall-clock，机器多快都不影响这条断言，CI 和本机应该给出
    /// 完全一致的结果。
    #[test]
    fn run_gc_单个job内部平铺着海量文件时_取消检查点确实接在热循环里_不是等整个目录扫完才停() {
        let job_count = 1usize;
        let files_per_job = 3_000usize;
        const TRIGGER_AT: usize = 500; // 远小于 files_per_job，也留够跟检查点间隔比较的空间。

        let root = temp_project_root("flat-job-deterministic-cancel");
        let dir = crate::hooks::isolation::isolation_root(&root, "job_huge", "pll_0").join("raw");
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..files_per_job {
            std::fs::write(dir.join(format!("file_{f}.bin")), b"x").unwrap();
        }

        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_for_hook = cancel.clone();
        let max_index_seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_index_seen_for_hook = max_index_seen.clone();
        set_entry_hook(move |i| {
            max_index_seen_for_hook.fetch_max(i, std::sync::atomic::Ordering::SeqCst);
            if i == TRIGGER_AT {
                cancel_for_hook.cancel();
            }
        });

        let summary = run_gc_with_options(&root, true, job_count, &cancel).unwrap();
        clear_entry_hook(); // 无论断言是否通过都要清，避免污染同线程后续跑的其它测试。

        let observed_max = max_index_seen.load(std::sync::atomic::Ordering::SeqCst);
        eprintln!("· 单 job {files_per_job} 平铺文件，钩子在第 {TRIGGER_AT} 个条目翻转取消，实际观察到的最大条目序号 = {observed_max}");
        assert!(summary.cancelled, "取消确实发生过，summary 必须如实反映");
        // 上界：检查点是"每处理 N 个条目查一次"，取消在第 TRIGGER_AT 个条目发生后，
        // 最坏情况要等到下一个 N 的整数倍才会被检查点观察到——这个上界给了整整一个
        // 检查点间隔的余量，同时远小于 files_per_job，足以跟"检查点被拿掉、跑到
        // files_per_job 才停"区分开。
        assert!(
            observed_max < TRIGGER_AT + CANCEL_CHECK_EVERY_N_ENTRIES,
            "取消发生在第 {TRIGGER_AT} 个条目之后，检查点应该在最多 {CANCEL_CHECK_EVERY_N_ENTRIES} 个条目内观察到并停手，\
             不该继续往后处理——实际观察到的最大条目序号 = {observed_max}（如果这个数接近或等于 {files_per_job}，\
             说明内层 `for entry in entries` 循环里那个按条目数取模的检查点被拿掉了）"
        );
        assert!(observed_max < files_per_job, "不该把这个 job 的整个平铺目录都扫完");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `gc_enabled`/`keep_recent_jobs` 各自唯一的一处真正读环境变量的地方——只在这一条
    /// 测试里做，其它编排测试全部走 `run_gc_with_options` 显式传参，避免这条测试的
    /// `set_var` 影响到并发跑的其它测试。
    #[test]
    fn gc_enabled与keep_recent_jobs读取环境变量_默认值与显式覆盖() {
        // 用一个仅本测试使用、绝不会被其它测试引用到的变量名集合，加锁保护跨测试并发——
        // 本文件唯一读写这两个变量的地方就是这条测试和生产代码本身，其它测试一律不碰
        // 环境变量，所以这里即使不加锁也不会被其它测试污染；仍然保守起见把整个检查串行化。
        static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_TEST_LOCK.lock().unwrap();

        unsafe { std::env::remove_var(GC_DISABLE_ENV) };
        unsafe { std::env::remove_var(GC_KEEP_ENV) };
        assert!(gc_enabled(), "默认（未设置环境变量）时必须是开启状态");
        assert_eq!(keep_recent_jobs(), DEFAULT_KEEP_RECENT_JOBS, "默认（未设置环境变量）时必须是内置默认值");

        unsafe { std::env::set_var(GC_DISABLE_ENV, "1") };
        assert!(!gc_enabled(), "设置为 1 之后必须报告为关闭");
        unsafe { std::env::set_var(GC_DISABLE_ENV, "0") };
        assert!(gc_enabled(), "设置为 0（不在真值集合里）之后必须仍是开启——不是任何非空值都算关闭");

        unsafe { std::env::set_var(GC_KEEP_ENV, "7") };
        assert_eq!(keep_recent_jobs(), 7, "设置为合法正整数时必须使用这个值");
        unsafe { std::env::set_var(GC_KEEP_ENV, "0") };
        assert_eq!(keep_recent_jobs(), DEFAULT_KEEP_RECENT_JOBS, "0 不是合法的保留数量，必须回退默认值而不是变成'保留 0 个'（那等于清空一切）");
        unsafe { std::env::set_var(GC_KEEP_ENV, "not-a-number") };
        assert_eq!(keep_recent_jobs(), DEFAULT_KEEP_RECENT_JOBS, "解析失败必须回退默认值，不是 panic 或者返回 0");

        unsafe { std::env::remove_var(GC_DISABLE_ENV) };
        unsafe { std::env::remove_var(GC_KEEP_ENV) };
    }

    /// 核心验收：K+2 个 job（K=默认 3）时只剩 K 个，且回收字节数 > 0。
    #[test]
    fn run_gc_超过保留数量的job被整体删除_只剩最近k个() {
        let root = temp_project_root("keep-k");
        // 造 5 个 job 目录，每个都只有 raw（没有 client.after 记录，天然无非终态记录），
        // 依次设置递增的 mtime（用 filetime 手段：睡眠制造真实时间差，避免依赖精确
        // 设置 mtime 的平台差异——这条测试不追求快，追求真实可信）。
        let mut job_ids = Vec::new();
        for i in 0..5 {
            let job_id = format!("job_{i}");
            write_raw_dir(&root, &job_id, &format!("pll_1_{i}"), b"payload-bytes");
            job_ids.push(job_id);
            std::thread::sleep(std::time::Duration::from_millis(1100)); // 保证 mtime 严格递增（部分文件系统 mtime 精度是秒级）。
        }

        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_removed, 2, "5 个 job，默认保留 3 个，应该整体删除最旧的 2 个");
        assert!(summary.bytes_reclaimed > 0, "必须打印真实回收字节数，不是 0 或摆设");

        let remaining: Vec<String> = std::fs::read_dir(root.join(".forge/local-actions")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(remaining.len(), 3, "只应该剩 3 个 job 目录");
        // 反证：剩下的必须是最近的 3 个（job_2/job_3/job_4），不是随便剩 3 个。
        for kept in ["job_2", "job_3", "job_4"] {
            assert!(remaining.contains(&kept.to_string()), "{kept} 应该被保留（它是较新的 3 个之一），实际剩下 {remaining:?}");
        }
        for removed in ["job_0", "job_1"] {
            assert!(!remaining.contains(&removed.to_string()), "{removed} 应该被删除（它是最旧的 2 个之一），实际剩下 {remaining:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核发现的真实缺陷（②）端到端复现：一个仍在正常下载中的 job——
    /// **目录自身的 mtime 早已冻结**（tmp 文件创建之后只追加内容，不再新建/删除目录
    /// 项），**但它的下载文件本身的 mtime 一直在动**——不应该因为被别的、更晚创建的
    /// job 挤出顶层 K 而被整体删除。这条 job 刻意构造成"没有任何 journal 记录、没有
    /// 持有锁"（真实的下载中场景就是这样：client.after 要等下载完成才会开始写
    /// journal/拿锁）——如果只靠 journal/锁这两道闸门，这个场景完全无法被保护，
    /// 只有正确的 mtime 排序本身才能防住它。
    #[test]
    fn run_gc_仍在下载中的job不会因为目录mtime冻结而被顶层淘汰() {
        let root = temp_project_root("in-progress-download-protected");

        // job_downloading：模拟一次仍在写入中的大文件下载——目录自身 mtime 被拨到
        // 很久以前（download 开始时创建 tmp 文件之后，目录再没有变化过），但文件自己
        // 的 mtime 保持"刚刚"（持续被追加写入的真实效果）。
        let downloading_dir = write_raw_dir(&root, "job_downloading", "pll_1_0", b"partial-download-bytes");
        let job_downloading_root = root.join(".forge/local-actions/job_downloading");
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::open(&job_downloading_root).unwrap().set_modified(long_ago).unwrap();
        // 反证前提：目录自身 mtime 确实被拨到了一小时前——用旧版"只看目录自身 mtime"
        // 的逻辑，这个 job 现在看起来就是"一小时没有任何动静"。
        assert!(std::fs::metadata(&job_downloading_root).unwrap().modified().unwrap() <= long_ago + std::time::Duration::from_secs(2));

        // 另外制造 3 个（默认 K）真正新的、正常完成的 job，把 job_downloading 挤出
        // "目录自身 mtime"意义上的顶层 K——如果排序键仍然是目录自身 mtime，
        // job_downloading 会被判定成"最旧的"而被整体删除。
        for i in 0..3 {
            write_raw_dir(&root, &format!("job_new_{i}"), &format!("pll_2_{i}"), b"x");
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }

        // 关键一步：在别的 3 个 job 都造完之后，再往 job_downloading **同一个既有文件**
        // （`write_raw_dir` 写的是 `app.apk`，这里必须原样复用这个名字——写一个新文件
        // 会新建目录项，反而把目录自身的 mtime 也带动了，测试就测不到它自称测的东西）
        // 重新写入一次——这正是"下载仍在进行"的真实效果：文件内容变化会更新**文件
        // 自己**的 mtime，但（因为文件早已存在、只是被打开覆写，不是新建/删除目录项）
        // **不会**更新目录自身的 mtime，目录自身的 mtime 依然停在上面拨的那个
        // "一小时前"。
        std::fs::write(downloading_dir.join("app.apk"), b"partial-download-bytes-more-appended").unwrap();

        // 一共 4 个 job、keep=3，必然会有恰好 1 个被整体删除——关键断言不是"没有任何
        // job 被删"（那是错的，K-cap 本来就会删一个），是"被删的那个绝不是
        // job_downloading"：它应该因为文件里最新的 mtime 排到前面，真正最旧的是
        // 3 个"新" job 里最先造出来的那个（job_new_0）。
        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_removed, 1, "4 个 job、keep=3，必然删掉恰好 1 个");
        assert!(downloading_dir.exists(), "job_downloading 不该是被删的那一个——它仍在被写入，只是目录自身的 mtime 冻结了");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反证：即使一个 job 是最旧的（该出界），只要它有非终态记录，也绝不删除。
    #[test]
    fn run_gc_非终态attempt即使是最旧的也不会被删除() {
        let root = temp_project_root("protect-non-terminal");
        for i in 0..5 {
            let job_id = format!("job_{i}");
            write_raw_dir(&root, &job_id, &format!("pll_1_{i}"), b"payload");
            if i == 0 {
                // 最旧的这个 job 有一条 Running 记录——模拟"controlling 进程已经不在了
                // （锁能拿到），但钩子子进程状态未知，不能断定安全"这种真实场景。
                seed_entry(&job_id, "att_1", JournalStatus::Running, &root);
            }
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }

        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_skipped_active, 1, "job_0 应该因为存在非终态记录被跳过，不是被删除");
        let remaining: Vec<String> = std::fs::read_dir(root.join(".forge/local-actions")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(remaining.contains(&"job_0".to_string()), "job_0 即使是最旧的也不该被删除，实际剩下 {remaining:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反证：job 锁被另一个进程占用时跳过，不报错、不删除。
    #[test]
    fn run_gc_job锁被占用时跳过不报错() {
        let root = temp_project_root("locked");
        for i in 0..5 {
            let job_id = format!("job_{i}");
            write_raw_dir(&root, &job_id, &format!("pll_1_{i}"), b"payload");
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        // 手动占住 job_0（本该被整体删除的最旧那个）的锁，模拟"另一个进程正在处理它"。
        let held_lock = journal::try_lock_job(&root, "job_0").unwrap();
        assert!(held_lock.is_some());

        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_skipped_locked, 1);
        let remaining: Vec<String> = std::fs::read_dir(root.join(".forge/local-actions")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(remaining.contains(&"job_0".to_string()), "锁被占用的 job 不该被删除，实际剩下 {remaining:?}");

        drop(held_lock);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 保留下来的 job 内部：老 attempt 被删，最新 attempt 保留，raw 目录完全不受影响。
    #[test]
    fn run_gc_保留的job内部只清理老attempt_raw目录不动() {
        let root = temp_project_root("kept-job-inner");
        write_raw_dir(&root, "job_hot", "pll_1_1000", b"raw-bytes-untouched");
        let old_attempt_dir = write_attempt_dir(&root, "job_hot", "att_1", b"old-attempt-bytes");
        seed_entry("job_hot", "att_1", JournalStatus::Failed, &root);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let new_attempt_dir = write_attempt_dir(&root, "job_hot", "att_2", b"new-attempt-bytes");
        seed_entry("job_hot", "att_2", JournalStatus::Succeeded, &root);

        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_removed, 0, "只有一个 job，在保留的 K 个之内，不该被整体删除");
        assert_eq!(summary.attempts_removed, 1, "att_1 是较老的终态 attempt，应该被删除");
        assert!(!old_attempt_dir.exists(), "att_1 的目录应该已经不存在");
        assert!(new_attempt_dir.exists(), "att_2 是最新的 attempt，必须保留");
        assert!(root.join(".forge/local-actions/job_hot/pll_1_1000/raw/app.apk").exists(), "raw 目录在保留的 job 内部这一层完全不清理");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反证：保留 job 内部，非终态的老 attempt 同样不删。
    #[test]
    fn run_gc_保留的job内部非终态老attempt不删() {
        let root = temp_project_root("kept-job-non-terminal");
        let running_dir = write_attempt_dir(&root, "job_hot", "att_1", b"still-running");
        seed_entry("job_hot", "att_1", JournalStatus::Running, &root);
        std::thread::sleep(std::time::Duration::from_millis(50));
        write_attempt_dir(&root, "job_hot", "att_2", b"newer");
        seed_entry("job_hot", "att_2", JournalStatus::Succeeded, &root);

        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.attempts_removed, 0, "att_1 状态是 Running（非终态），即使不是最新也不该被删除");
        assert!(running_dir.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ============ 反证：拿掉安全闸之后，对应的用例必须变红 ============
    // 这两条不是新增功能测试，是给"路径守卫"和"非终态检查"两道闸门本身的判别力做记录：
    // 如果调用方以后手滑漏掉了其中一次调用，上面对应的测试就应该失败，而不是继续绿。
    // 下面用直接调用底层函数、绕开 run_gc 编排的方式复现"闸门被跳过"的效果，
    // 证明如果 run_gc 不作这个检查，行为会有实质差异（不是空对空的断言）。

    #[test]
    fn 反证_journal_has_non_terminal_entry对全终态journal返回false() {
        let root = temp_project_root("reverse-terminal-check");
        seed_entry("job_x", "att_1", JournalStatus::Succeeded, &root);
        let journal = Journal::load(&root, "job_x").unwrap();
        assert!(!journal_has_non_terminal_entry(&journal), "全部终态时不该被判定为非终态——否则会把这条防线变成'恒为真'的摆设，永远不清理任何东西");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核发现的真实缺陷（①）：`Unknown` 必须被这条检查视为"不安全/未
    /// 确认"——它对 `JournalStatus::is_terminal()` 是 true，但从"删除是否安全"的角度
    /// 恰恰相反。如果这条检查内部用的是 `!is_terminal()` 而不是
    /// `JournalStatus::is_unconfirmed()`，这条测试会失败（`Unknown` 会被误判成安全）。
    #[test]
    fn journal_has_non_terminal_entry对unknown状态返回true_不能被is_terminal的定义带偏() {
        let root = temp_project_root("unknown-is-unconfirmed");
        seed_entry("job_x", "att_1", JournalStatus::Unknown, &root);
        let journal = Journal::load(&root, "job_x").unwrap();
        assert!(journal_has_non_terminal_entry(&journal), "Unknown 必须被视为'还不能确定安全'，不能因为它对 is_terminal() 是 true 就被当成安全");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 反证_stale_attempt_ids不会把当前最新attempt也列进候选() {
        let root = temp_project_root("reverse-stale-latest");
        seed_entry("job_x", "att_1", JournalStatus::Succeeded, &root);
        seed_entry("job_x", "att_2", JournalStatus::Succeeded, &root);
        let journal = Journal::load(&root, "job_x").unwrap();
        let stale = stale_attempt_ids(&journal);
        let ids: Vec<&str> = stale.iter().map(|(_, _, id)| id.as_str()).collect();
        assert_eq!(ids, vec!["att_1"], "att_2 是最新的，不该出现在候选删除名单里——否则会把当前有效的 attempt 也删掉");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 顶层 job 目录本身是符号链接时，`entry.file_type()?.is_dir()`（`lstat` 语义，不
    /// 跟随符号链接）会在进入 `jobs` 列表之前就把它过滤掉——这条测试确认这个过滤器
    /// 本身按预期工作，**但它证明不了 [`gc_target_stays_within_root`] 这道守卫本身有没有
    /// 用**：这个场景走不到那次调用，守卫在这里天然是摆设。真正需要守卫的场景在下面
    /// `run_gc_保留job内部_attempt_id含dotdot时不会逃逸到root之外` 那条——那里
    /// `isolation_root` 直接用 journal 里的 `attempt_id` 字符串做路径拼接，不经过
    /// `read_dir`/`is_dir` 这层过滤，也不涉及任何符号链接，`remove_dir_all` 自身
    /// 「不跟随顶层符号链接」这条保护同样帮不上忙——那才是这道守卫唯一真正挡住东西的
    /// 地方。（这条注释本身是一次真实的自我纠正：最初把这条 symlink 测试当成"端到端
    /// 证明守卫有用"提交前做了一次真正的 mutation 测试——把守卫改成 `if false && ...`
    /// 之后重跑这条测试，期待它变红，结果它仍然是绿的——才发现保护它的根本不是这道
    /// 守卫，是更早的 `is_dir()` 过滤 + `remove_dir_all` 自身对顶层符号链接的既有行为。
    /// 如果没有做这次反证，这条测试会带着一个错误的"证明了什么"的说法被提交。）
    #[cfg(unix)]
    #[test]
    fn run_gc_顶层job目录是符号链接时被is_dir过滤_不会进入删除候选() {
        let root = temp_project_root("job-dir-is-symlink");
        let local_actions = root.join(".forge").join("local-actions");
        std::fs::create_dir_all(&local_actions).unwrap();

        let outside = root.join("outside-secret");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("do-not-delete-me"), b"precious").unwrap();
        std::os::unix::fs::symlink(&outside, local_actions.join("job_evil")).unwrap();

        let summary = run_gc_with_options(&root, true, 0, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.jobs_removed, 0);
        assert!(outside.join("do-not-delete-me").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// **这才是路径守卫真正挡住东西的场景**：journal 文件里的 `attempt_id` 字段是纯
    /// 反序列化得到的 `String`，没有任何字符集/`..`约束（跟 `cli::pull::safe_join`
    /// 处理不可信 `relative_path` 是同一类风险，来源不同——那边来自 manager 转发的
    /// 上报，这里来自本地 journal 文件，但两者共同点是"值本身不受这段代码控制，可能是
    /// 手工改过的、损坏的，或者未来某次改动不小心把不可信输入喂给了它"）。
    /// `isolation_root(project_root, job_id, id)` 是纯 `PathBuf::join`，不做任何校验
    /// ——如果 `attempt_id` = `"../../../outside-secret"`，拼出来的路径会真的逃出
    /// `.forge/local-actions/` 甚至 `project_root` 本身。这条路径**不经过**顶层的
    /// `read_dir`/`is_dir()` 过滤（它是从 journal 直接算出来的，不是枚举目录得到的），
    /// 也**不涉及任何符号链接**（`remove_dir_all` 对顶层符号链接的保护在这里完全无效，
    /// 因为压根没有符号链接——这是一个纯粹的字符串路径拼接逃逸）。
    ///
    /// ⚠️ 2026-09-09 更新：这个具体的 `escape_id`（三层 `../` 逃出总根目录）现在会先被
    /// [`is_valid_attempt_id`] 挡住（它根本不是 `att_<数字>` 形状），路径守卫在这条用例
    /// 里退化成第二层、不一定会被真正走到。**逃出 job 自己边界、但仍在总根目录之内**
    /// 的场景（`"../job_victim"` 这种）才是路径守卫收紧到"job 自己的目录"之后唯一真正
    /// 挡住东西的地方——见下面
    /// `run_gc_attempt_id指向另一个job时拒绝_不会误删受害job` 那条。这条测试依然保留：
    /// 它证明"就算 `is_valid_attempt_id` 被绕过或者改坏了，路径守卫本身仍然是一道
    /// 独立生效的防线"。
    #[test]
    fn run_gc_保留job内部_attempt_id含dotdot时不会逃逸到root之外() {
        let root = temp_project_root("attempt-id-dotdot-escape");
        let outside = root.join("outside-secret");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("do-not-delete-me"), b"precious").unwrap();

        // job_x 在保留的 K 个之内（这里只有它一个 job，天然被保留）。
        // 老 attempt（该被清理）的 attempt_id 本身就是 dotdot 逃逸串——它在 journal 里
        // 有记录，但**没有**对应的真实 `job_x/<escape_id>/` 目录（这本来就是这个场景的
        // 真实性：攻击/损坏构造的是字符串，不会真的先建出一个名字带 `../` 的目录）。
        // `job_x` 本身必须是 `.forge/local-actions/` 下的真实目录（`write_attempt_dir`
        // 顺带建出来），否则它在顶层 `read_dir` 枚举时根本不会被当成"保留下来的 job"
        // 处理，`escape_id` 那条 stale attempt 也就永远走不到需要被测的那段代码——
        // 新 attempt 是正常值，确保老的那条会被 `stale_attempt_ids` 判定为候选。
        let escape_id = "../../../outside-secret";
        write_attempt_dir(&root, "job_x", "att_2", b"current");
        seed_entry("job_x", escape_id, JournalStatus::Succeeded, &root);
        std::thread::sleep(std::time::Duration::from_millis(5));
        seed_entry("job_x", "att_2", JournalStatus::Succeeded, &root);

        // 确认这个 escape_id 拼出来的路径确实指向 outside（不是测试自己搭错了场景）——
        // `isolation_root` 返回的是未 canonicalize 的原始拼接结果（字面带着 `..`
        // 分量），要 canonicalize 之后才能跟 `outside` 比较是不是同一个真实位置。
        let escaped_path = crate::hooks::isolation::isolation_root(&root, "job_x", escape_id);
        assert_eq!(
            escaped_path.canonicalize().expect("escape_id 拼出来的路径必须真实存在，反证前提才成立"),
            outside.canonicalize().unwrap(),
            "反证前提：escape_id 拼出来的路径解析后必须恰好等于 outside，否则这条测试没有测到它自称测的东西"
        );

        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.attempts_removed, 0, "dotdot 逃逸的 attempt 目录不该被计入删除成功——必须被路径守卫拒绝");
        assert!(outside.join("do-not-delete-me").exists(), "路径守卫必须在真正 remove_dir_all 之前生效——outside-secret 必须原封不动");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核发现的**最严重**缺陷（③）：`attempt_id = "../job_victim"` 拼出来
    /// 的路径**仍然落在 `.forge/local-actions/` 总根目录之内**（只是越过了当前 job
    /// 自己的边界），如果守卫的边界是"整个总根目录"而不是"当前 job 自己的目录"，
    /// 这条路径会被错误放行——删掉的是同一个根目录下**另一个** job 的数据，而那个
    /// job 完全可能正处于 Running 状态。这条测试就是最贴近真实攻击面的那个场景，两道
    /// 防线（`is_valid_attempt_id` 白名单 + 收紧到 job 自己目录的路径守卫）任何一道
    /// 独立生效都能挡住它，但只有两道都失效时它才会真的发生——下面的 mutation 测试
    /// 会同时禁用两道防线来复现原始缺陷，证明这不是纸上谈兵。
    #[test]
    fn run_gc_attempt_id指向另一个job时拒绝_不会误删受害job() {
        let root = temp_project_root("cross-job-escape");
        // 受害 job：真实存在、处于 Running（非终态）——如果被误删，是本仓库判据里
        // "删掉一个别人正在用的东西"这个最坏形态。
        let victim_dir = write_attempt_dir(&root, "job_victim", "att_1", b"victim-data-do-not-delete");
        seed_entry("job_victim", "att_1", JournalStatus::Running, &root);

        // 攻击者 job：自己有一条正常的最新 attempt（保持"保留"资格），外加一条老的、
        // attempt_id 被构造成越过自己边界、指向 job_victim 的记录。
        write_attempt_dir(&root, "job_attacker", "att_2", b"attacker-current");
        seed_entry("job_attacker", "../job_victim", JournalStatus::Succeeded, &root);
        std::thread::sleep(std::time::Duration::from_millis(5));
        seed_entry("job_attacker", "att_2", JournalStatus::Succeeded, &root);

        // 反证前提：这个 attempt_id 拼出来的路径确实指向 job_victim 整个目录，
        // 且确实仍然落在 `.forge/local-actions/` 总根目录之内（不是逃出总根目录那种
        // 更容易被发现的形状——这正是它危险的地方）。
        let local_actions_root = root.join(".forge").join("local-actions");
        let escaped = crate::hooks::isolation::isolation_root(&root, "job_attacker", "../job_victim");
        assert_eq!(escaped.canonicalize().unwrap(), local_actions_root.join("job_victim").canonicalize().unwrap(), "反证前提：escape 路径必须恰好指向 job_victim");
        assert!(gc_target_stays_within_root(&local_actions_root, &escaped), "反证前提：这条路径必须仍在总根目录之内——它能绕过'只查总根目录'这层检查，正是这条测试要证明的攻击面");

        let summary = run_gc_with_options(&root, true, DEFAULT_KEEP_RECENT_JOBS, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(summary.attempts_removed, 0, "跨 job 逃逸的 attempt_id 不该被计入任何删除成功");
        assert!(victim_dir.exists(), "job_victim 的 att_1 必须原封不动——它是另一个 job 的数据，且状态是 Running");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核（A4 缺口③）：性能没量过，就不能在交付说明里写"性能没问题"——
    /// 这条测试造一个有代表性规模的 `.forge/local-actions/` 树（2000 个 job，每个 10
    /// 个文件，共 2 万文件——量级来自"多个不同 job 各自攒了一批小文件"这个真实场景，
    /// 不是随手拍的），跑一次完整 GC（keep=0，强制全量扫描+删除），把耗时打印出来。
    /// `#[ignore]`：真实创建/删除 2 万个文件在满并发 `cargo test` 里会明显拖慢整体
    /// 时间，不适合默认跑；用 `cargo test -p forge-client --lib
    /// dir_max_activity_mtime_与run_gc_在两万文件规模下的真实耗时 -- --ignored`
    /// 手动跑。**实测结果（2026-09-09，本机 Apple Silicon，APFS，连续 4 次单独运行，
    /// 含 1 次 `--release`）**：2000 job × 10 文件/job = 20000 文件，
    /// `run_gc_with_options` 完整跑一遍（含 `dir_max_activity_mtime` 递归 stat 排序 +
    /// 逐 job 删除时的 `dir_size_bytes` 递归 stat + `remove_dir_all`）耗时
    /// **1.328s（release）/ 1.383s / 1.393s / 1.423s（三次 debug）**，稳定在
    /// **约 1.3–1.4 秒**这个区间——换算下来平均每个 job（10 个文件）约 0.7ms，
    /// 随文件数量看起来接近线性，2 万文件量级下没有出现二次方级别的性能坍塌（这四个
    /// 数字是原始实测值，不是估算或四舍五入拍出来的）。⚠️ **第三轮复核收窄的措辞**：
    /// 这是 `keep=0`（扫描全部 job + 删除全部 2000 个）的端到端耗时，不是纯扫描/纯
    /// 排序的独立基准——只能说"本机一次完整 GC 的端到端参考"，不能说"扫描性能已
    /// 验收"。这个数字写进了 `TODO.md`，不在这轮复核范围内改设计（复核明确说
    /// "不用改设计，但要量一个数"）；如果生产环境的 job 数远超这个量级（比如十万级），
    /// 需要重新测一次，不能沿用这条注释的数字——这条测试本身可以直接复用（改
    /// `job_count` 常量），不需要重写。
    #[test]
    #[ignore = "真实创建/删除 2 万个文件，默认不跑；见本测试文档注释里的实测结果"]
    fn dir_max_activity_mtime_与run_gc_在两万文件规模下的真实耗时() {
        let root = temp_project_root("perf-20k-files");
        let job_count = 2000;
        let files_per_job = 10;
        for i in 0..job_count {
            let job_id = format!("job_{i:05}");
            let dir = crate::hooks::isolation::isolation_root(&root, &job_id, &format!("pll_{i}")).join("raw");
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..files_per_job {
                std::fs::write(dir.join(format!("file_{f}.bin")), vec![0u8; 64]).unwrap();
            }
        }
        let total_files = job_count * files_per_job;

        let start = std::time::Instant::now();
        let summary = run_gc_with_options(&root, true, 0, &tokio_util::sync::CancellationToken::new()).unwrap();
        let elapsed = start.elapsed();

        eprintln!("· 性能实测：{job_count} 个 job × {files_per_job} 文件/job = {total_files} 文件，run_gc_with_options(keep=0) 耗时 {elapsed:?}，删除 {} 个 job 目录，回收 {} 字节", summary.jobs_removed, summary.bytes_reclaimed);
        assert_eq!(summary.jobs_removed, job_count, "keep=0 应该把全部 job 都当出界处理");

        let _ = std::fs::remove_dir_all(&root);
    }
}
