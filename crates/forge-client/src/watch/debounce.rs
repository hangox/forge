//! 事件去抖与归并（docs/client/02「事件去抖与归并」）——**平台无关的纯逻辑**，这次投入
//! 测试最多的部分。
//!
//! ```text
//! 事件 → 归并队列（HashMap<path, 最新事件类型> —— 这里简化成 HashSet<PathBuf>）
//!      → 200ms 静默期（自最后一个事件起算）后成批取出
//! ```
//!
//! **跟 docs 字面描述的一处偏差，明确说明理由**：docs 写的归并队列类型是
//! `HashMap<path, 最新事件类型>`，这里用 `HashSet<PathBuf>`——docs 自己后一句话就说明了
//! 为什么"最新事件类型"这个信息不需要真的保留："归并到路径最终状态而不是重放事件序列
//! ——事件序列在三平台上形态各异，最终状态语义统一且幂等"。既然下游（`engine.rs`）
//! 拿到归并结果后一律靠 `stat` 判断"存在→upsert，不存在→delete"，从来不会去读"这个路径
//! 最后一次是 Create 还是 Modify"，那么在归并队列里保留事件类型就是一个永远不会被消费
//! 的字段——用 `HashSet` 少一个字段，行为完全等价，不是偷懒漏做，是把"数据结构里不该有
//! 从不消费的字段"这条一般原则应用到这里。
//!
//! **静默期是"自最后一个事件起算"，不是"固定窗口"**：每来一个新事件都重置倒计时——这样
//! 编辑器原子保存的 Create+Rename 序列（通常间隔几毫秒到几十毫秒）会被同一次静默期完整
//! 吸收；人连续敲 ⌘S 也大多落进同一批。用 `tokio::time::timeout` 包一层
//! `rx.recv()`——超时说明"从上一个事件起已经过了 200ms 没有新事件"，这就是"静默期已过"
//! 的定义，不需要单独维护一个 deadline 变量手动比较时间。

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::mpsc;

pub const DEFAULT_QUIET_PERIOD: Duration = Duration::from_millis(200);

/// 单条归一化事件——`engine.rs` 把 notify 的原始事件（一条事件可能带多个 path，比如
/// rename）拆成多条 `RawEvent` 喂进这里，这一层不关心事件类型，只关心"这个路径动了"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEvent {
    pub path: PathBuf,
}

/// 归并+去抖循环——**没有事件时无限等待，不轮询、不消耗 CPU**（`rx.recv()` 本身是
/// 阻塞等待，不是 `loop { try_recv(); sleep() }` 那种忙等）。`on_batch` 每次收到的是
/// 这次静默期内所有去重后的路径，按插入顺序不保证（`HashSet` 天然无序）——`engine.rs`
/// 后续会对每个路径单独 `stat`，顺序不影响正确性。
///
/// 循环会在 `rx` 关闭（所有 sender 被 drop）后自然退出，不是异常路径。
pub async fn run(mut rx: mpsc::Receiver<RawEvent>, quiet_period: Duration, mut on_batch: impl FnMut(HashSet<PathBuf>)) {
    let mut pending: HashSet<PathBuf> = HashSet::new();

    loop {
        let Some(first) = rx.recv().await else { break };
        pending.insert(first.path);

        loop {
            match tokio::time::timeout(quiet_period, rx.recv()).await {
                Ok(Some(event)) => {
                    pending.insert(event.path);
                }
                // 静默期到了：从上一个事件起已经过了 `quiet_period` 没有新事件。
                Err(_elapsed) => break,
                // channel 关闭——把这一批剩下的取出去之后，外层循环的 `rx.recv()` 会
                // 立刻拿到 `None` 并退出，这里不需要特殊处理，正常 `break` 出内层循环即可。
                Ok(None) => break,
            }
        }

        let batch = std::mem::take(&mut pending);
        on_batch(batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// 【发现记录，不是顺手写写】第一版这批测试全部用"发一次事件 → `advance()` → 一次
    /// `yield_now()`"驱动，四条里三条"碰巧"通过了——后来才意识到那三条根本没有真的验证
    /// "静默期到期触发批次"这条机制：它们的最终断言都发生在 `drop(tx)` **之后**，而
    /// `run()` 的内层循环收到 channel 关闭（`rx.recv()` 返回 `None`）时会**同样**把当前
    /// `pending` 当一批 flush 出去——也就是说，就算 `tokio::time::timeout` 从来没有真正
    /// 到期过，只要最后 `drop(tx)`，`pending` 里累积的所有事件也会被当成"一批"吐出来，
    /// 断言照样能通过。真正会区分"静默期机制是否工作"的只有
    /// `events_separated_by_more_than_the_quiet_period_produce_separate_batches`
    /// 这一条（它需要在中途真的观察到第一批已经独立落地，再发第二个事件）——也正是这条
    /// 第一次跑起来就失败了（生产逻辑本身没问题，是测试驱动方式有问题，见下面 `settle()`
    /// 的注释）。修完之后，为了让其它几条也真正验证"到期机制"本身（而不是巧合般地被
    /// `drop(tx)` 兜底出正确结果），全部加了中途 `settle_until` 断言，不再只在最后验证。
    ///
    /// `#[tokio::test(start_paused = true)]` 让 tokio 的时钟从"暂停"状态开始，
    /// `tokio::time::advance()` 手动推进虚拟时间，测试不会因为真实调度延迟（CI 机器负载）
    /// 产生 flaky，也不用真的花几百毫秒跑一条单测——但 `advance()` 本身只是"把时钟值往前
    /// 挪一下，再 `yield_now()` 一次"（看过 tokio 源码确认的，不是猜的），它既不保证
    /// 被驱动的任务已经"追上"到正确的 await 点再推进时钟，也不保证推进后任务已经真的被
    /// 唤醒执行完——`send().await` 完成只代表数据进了 channel 缓冲区，不代表接收方任务
    /// 已经被调度过；如果在它还没跑到 `timeout(quiet_period, rx.recv())` 那一行之前就
    /// `advance()`，这次推进根本没有已注册的定时器可以命中。`settle()` 用有界循环反复
    /// `yield_now()`，`settle_until()` 额外轮询一个条件，两者都不依赖"一次 yield 就够"
    /// 这个不成立的假设。
    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    async fn settle_until(mut condition: impl FnMut() -> bool) {
        for _ in 0..50 {
            if condition() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("轮询 50 轮后条件仍未满足");
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_event_is_emitted_after_the_quiet_period() {
        let (tx, rx) = mpsc::channel(16);
        let batches: Arc<Mutex<Vec<HashSet<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let batches_clone = batches.clone();

        let handle = tokio::spawn(run(rx, DEFAULT_QUIET_PERIOD, move |batch| {
            batches_clone.lock().unwrap().push(batch);
        }));

        tx.send(RawEvent { path: PathBuf::from("a.txt") }).await.unwrap();
        settle().await; // 让 run() 任务先跑到 timeout(quiet_period, rx.recv()) 那一行，注册好定时器
        tokio::time::advance(DEFAULT_QUIET_PERIOD + Duration::from_millis(10)).await;
        // 【这条断言必须在 drop(tx) 之前】——只有这样才能确认批次是被静默期到期真正
        // 触发的，不是被后面的 channel 关闭兜底出来的。
        settle_until(|| batches.lock().unwrap().len() == 1).await;

        drop(tx);
        handle.await.unwrap();

        let batches = batches.lock().unwrap();
        assert_eq!(batches.len(), 1, "应该恰好归并成一批");
        assert_eq!(batches[0], HashSet::from([PathBuf::from("a.txt")]));
    }

    /// 编辑器原子保存的典型序列：写临时文件（Create）+ rename 覆盖（Modify/Remove），
    /// 间隔几毫秒——这条测试用两个相隔 50ms（远小于 200ms 静默期）的事件模拟，断言归并成
    /// **一批**，不是两批。
    #[tokio::test(start_paused = true)]
    async fn rapid_successive_events_on_the_same_quiet_window_merge_into_one_batch() {
        let (tx, rx) = mpsc::channel(16);
        let batches: Arc<Mutex<Vec<HashSet<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let batches_clone = batches.clone();

        let handle = tokio::spawn(run(rx, DEFAULT_QUIET_PERIOD, move |batch| {
            batches_clone.lock().unwrap().push(batch);
        }));

        tx.send(RawEvent { path: PathBuf::from("editor-tmp.txt") }).await.unwrap();
        settle().await;
        tokio::time::advance(Duration::from_millis(50)).await;
        settle().await;
        tx.send(RawEvent { path: PathBuf::from("editor-tmp.txt") }).await.unwrap();
        settle().await;

        tokio::time::advance(DEFAULT_QUIET_PERIOD + Duration::from_millis(10)).await;
        settle_until(|| batches.lock().unwrap().len() == 1).await;

        drop(tx);
        handle.await.unwrap();

        let batches = batches.lock().unwrap();
        assert_eq!(batches.len(), 1, "间隔小于静默期的连续事件应该合并成一批，不是各自触发一批");
    }

    /// 【锁住"自最后一个事件起算"这条语义,不是"固定窗口"】两个事件间隔正好等于静默期
    /// （事件2 恰好在事件1 之后 `quiet_period` 时刻到达，此时事件1 触发的静默期判定还没有
    /// 落地，事件2 会重置它），第三个事件在那之后再等一个完整静默期——如果实现错误地
    /// 用"固定窗口"（从第一个事件起算 200ms，不管中途有没有新事件），这条测试会看到
    /// 两批而不是一批；如果用"自最后事件起算"（正确实现），三个事件因为两两间隔都不超过
    /// 静默期，应该合并成一批。
    #[tokio::test(start_paused = true)]
    async fn quiet_period_resets_on_every_new_event_not_a_fixed_window() {
        let (tx, rx) = mpsc::channel(16);
        let batches: Arc<Mutex<Vec<HashSet<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let batches_clone = batches.clone();

        let handle = tokio::spawn(run(rx, DEFAULT_QUIET_PERIOD, move |batch| {
            batches_clone.lock().unwrap().push(batch);
        }));

        tx.send(RawEvent { path: PathBuf::from("a.txt") }).await.unwrap();
        settle().await;
        tokio::time::advance(Duration::from_millis(150)).await;
        settle().await;
        tx.send(RawEvent { path: PathBuf::from("b.txt") }).await.unwrap();
        settle().await;
        tokio::time::advance(Duration::from_millis(150)).await;
        settle().await;
        tx.send(RawEvent { path: PathBuf::from("c.txt") }).await.unwrap();
        settle().await;

        tokio::time::advance(DEFAULT_QUIET_PERIOD + Duration::from_millis(10)).await;
        settle_until(|| batches.lock().unwrap().len() == 1).await;

        drop(tx);
        handle.await.unwrap();

        let batches = batches.lock().unwrap();
        assert_eq!(batches.len(), 1, "累计跨度超过 200ms，但每两个相邻事件间隔都小于静默期，应该合并成一批");
        assert_eq!(batches[0], HashSet::from([PathBuf::from("a.txt"), PathBuf::from("b.txt"), PathBuf::from("c.txt")]));
    }

    /// 两批真正独立的事件（间隔超过静默期）应该产出两批，不能因为"归并逻辑"被过度合并。
    #[tokio::test(start_paused = true)]
    async fn events_separated_by_more_than_the_quiet_period_produce_separate_batches() {
        let (tx, rx) = mpsc::channel(16);
        let batches: Arc<Mutex<Vec<HashSet<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let batches_clone = batches.clone();

        let handle = tokio::spawn(run(rx, DEFAULT_QUIET_PERIOD, move |batch| {
            batches_clone.lock().unwrap().push(batch);
        }));

        tx.send(RawEvent { path: PathBuf::from("a.txt") }).await.unwrap();
        settle().await;
        tokio::time::advance(DEFAULT_QUIET_PERIOD + Duration::from_millis(10)).await;
        settle_until(|| batches.lock().unwrap().len() == 1).await;

        tx.send(RawEvent { path: PathBuf::from("b.txt") }).await.unwrap();
        settle().await;
        tokio::time::advance(DEFAULT_QUIET_PERIOD + Duration::from_millis(10)).await;
        settle_until(|| batches.lock().unwrap().len() == 2).await;

        drop(tx);
        handle.await.unwrap();

        let batches = batches.lock().unwrap();
        assert_eq!(batches.len(), 2, "间隔超过静默期的事件应该独立成批");
        assert_eq!(batches[0], HashSet::from([PathBuf::from("a.txt")]));
        assert_eq!(batches[1], HashSet::from([PathBuf::from("b.txt")]));
    }

    /// 同一路径在同一个静默期内重复出现（比如先 Create 后 Modify）应该在这一批里只算一次
    /// ——`HashSet` 天然去重，这条测试锁住的是"归并确实发生了"，不是巧合。
    #[tokio::test(start_paused = true)]
    async fn duplicate_paths_within_the_same_batch_are_deduplicated() {
        let (tx, rx) = mpsc::channel(16);
        let batches: Arc<Mutex<Vec<HashSet<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let batches_clone = batches.clone();

        let handle = tokio::spawn(run(rx, DEFAULT_QUIET_PERIOD, move |batch| {
            batches_clone.lock().unwrap().push(batch);
        }));

        for _ in 0..5 {
            tx.send(RawEvent { path: PathBuf::from("a.txt") }).await.unwrap();
        }
        settle().await;
        tokio::time::advance(DEFAULT_QUIET_PERIOD + Duration::from_millis(10)).await;
        settle_until(|| batches.lock().unwrap().len() == 1).await;

        drop(tx);
        handle.await.unwrap();

        let batches = batches.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1, "同一路径重复出现 5 次应该只在归并结果里出现一次");
    }
}
