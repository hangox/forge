//! 大规模工程文件监听静默失效——独立最小复现程序（阶段4，deploy-runner 真实部署撞到的
//! bug 的调查用脚本）。**不是** CLI 的一部分，也不是 QA 正式测试资产：这是 developer 按
//! team-lead 的要求，为了避免每次迭代都走一遍完整 daemon+IPC 流程（真实 `ensure-watch`
//! 一次 95~124s）而写的快速复现工具——直接调生产代码路径 `WatchEngine::start()`（不是
//! 重新手写一遍 notify 调用），对着一棵合成目录树跑，观测"注册完成之后新建的文件，能不能
//! 在限时内被真的收进 manifest"。
//!
//! 已确认的真实现象（deploy-runner 真实部署实测）：acme_android 完整版 4311 个目录 →
//! 新建文件后 `entryCount` 纹丝不动、`dirtyFullRescan` 恒 `false`、notify 不报任何错，
//! 完全静默失效；同一工程的~10目录子集配置版本正常；合成扁平结构测到 4002 个目录仍然正常。
//! 三个维度（目录数/嵌套深度/文件总数）没有解耦验证过，这个脚本就是为了把它们拆开测。
//!
//! 用法（三个轴独立可控，不预设"目录数是唯一自变量"这个结论）：
//! ```bash
//! cargo run -p forge-client --example watch_scale_repro -- \
//!   --num-dirs 4311 --depth 8 --files-per-dir 6 --canary-timeout-secs 8
//! ```
//! - `--num-dirs`：目录总数目标（不含工程根本身）。
//! - `--depth`：树的目标嵌套深度（根算第 0 层）；实际会尽量均匀分层直到凑够 `--num-dirs`。
//! - `--files-per-dir`：**已注册**目录各自初始放几个文件（影响初始全量扫描的文件总数，
//!   不影响注册了多少个 watch——`register_watches` 只 watch 目录，这个参数存在的意义正是
//!   用来验证"文件总数本身是不是也是一个独立自变量"这个开放问题）。
//! - `--canary-timeout-secs`：等每个哨兵文件被发现的超时（默认 8s，留够 FSEvents 正常
//!   延迟的余量）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use forge_client::config::ProjectSyncConfig;
use forge_client::watch::engine::WatchEngine;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();

    let args = Args::parse()?;
    println!("参数: num_dirs={} depth={} files_per_dir={} canary_timeout={:?}", args.num_dirs, args.depth, args.files_per_dir, args.canary_timeout);

    let root = std::env::temp_dir().join(format!("forge-watch-scale-repro-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).context("创建根目录失败")?;
    println!("合成树根目录: {}", root.display());

    let gen_start = Instant::now();
    let dirs = build_synthetic_tree(&root, args.num_dirs, args.depth, args.files_per_dir)?;
    println!("① 合成树生成完毕: {} 个目录，耗时 {:?}", dirs.len(), gen_start.elapsed());

    let sync_config = ProjectSyncConfig { exclude: Vec::new(), ..Default::default() };

    let start_time = Instant::now();
    let engine = WatchEngine::start(root.clone(), sync_config).await.context("WatchEngine::start 失败")?;
    println!("② WatchEngine::start 完成（初始全量扫描 + 全部 watch 注册），耗时 {:?}", start_time.elapsed());
    println!("   初始 manifest 条目数: {}", engine.manifest.lock().unwrap().entries.len());

    // 哨兵覆盖首/中/尾三个位置——不假设"只有末尾注册的目录会失效"这一种失效模式，
    // 首/中位置如果也失效，说明问题不是"注册到某个数量之后才开始出问题"这么简单。
    let sample_indices = pick_sample_indices(dirs.len());
    println!("③ 选取 {} 个哨兵目录（首/中/尾均匀采样），逐个创建哨兵文件并观测", sample_indices.len());

    let mut results = Vec::new();
    for (i, idx) in sample_indices.iter().enumerate() {
        let dir = &dirs[*idx];
        let canary_name = format!("__canary_{i}.txt");
        let canary_path = dir.join(&canary_name);
        let canary_rel = pretty_rel(&root, &canary_path);

        let created_at = Instant::now();
        std::fs::write(&canary_path, format!("canary-{i}").as_bytes()).with_context(|| format!("写哨兵文件失败: {}", canary_path.display()))?;

        let detected = wait_until(|| engine.manifest.lock().unwrap().entries.contains_key(&canary_rel), args.canary_timeout).await;
        let elapsed = created_at.elapsed();

        let verdict = if detected { format!("✓ 命中，耗时 {elapsed:?}") } else { format!("✗ 超时未命中（{:?} 后仍未出现在 manifest）", args.canary_timeout) };
        println!("   [{i:>2}] dir #{idx:>6}/{:<6} {canary_rel:<60} {verdict}", dirs.len() - 1);
        results.push((*idx, detected, elapsed));
    }

    let hit = results.iter().filter(|(_, d, _)| *d).count();
    let miss = results.len() - hit;
    println!("④ 汇总: {hit} 命中 / {miss} 超时（共 {} 个哨兵）", results.len());
    if miss > 0 {
        println!("   复现成功：存在哨兵超时未命中，说明这个规模下文件监听确实（部分或全部）静默失效。");
    } else {
        println!("   未复现：这个规模下全部哨兵都被正常收到，说明失效阈值比这次参数更高，或者跟这次没变的某个维度有关。");
    }

    engine.stop().await;
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

/// 轮询直到条件成立或超时——不是盲等固定时长，理由跟 `watch/engine.rs` 测试里的
/// `wait_until` 一致：FSEvents 延迟不可精确预测，轮询用"条件真的满足了"作为完成信号，
/// 但这里额外需要一个"超时后返回 false 而不是 panic"的版本，因为超时本身就是我们要
/// 观测和统计的结果，不是测试失败。
async fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        if condition() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 构造一棵目标目录数/深度都可控的合成树：BFS 分层展开，每层的分支因子按
/// `num_dirs.pow(1/depth)` 估算，展开到凑够 `num_dirs` 个目录为止（可能提前打住，也可能
/// 最后一层不满，都不影响"总目录数≈num_dirs、最大深度≈depth"这两个目标）。
/// `depth=0` 或 `1` 时退化成一层扁平结构（对应 Axis A：只变目录数，不变深度）。
/// 每个创建出来的目录（不含根）都会写 `files_per_dir` 个占位文件。返回值：全部创建出的
/// 目录的绝对路径列表，顺序是创建顺序（BFS 层序）——调用方用它做采样，不代表 `notify`
/// 内部注册这些 watch 的实际顺序（`register_watches_under` 走的是 `walkdir` 的遍历顺序，
/// 这里刻意不假设两者一致，只是需要一个确定的、覆盖首中尾的采样基准）。
fn build_synthetic_tree(root: &Path, num_dirs: usize, depth: usize, files_per_dir: usize) -> Result<Vec<PathBuf>> {
    let mut all_dirs = Vec::with_capacity(num_dirs);
    if num_dirs == 0 {
        return Ok(all_dirs);
    }
    let depth = depth.max(1);
    // 分支因子：depth 层展开要覆盖 num_dirs 个节点，取 ceil(num_dirs^(1/depth))，
    // 至少为 1（depth 层每层 1 个子目录的线性链，对应"只测深度、不测扇出"的场景）。
    let branch = ((num_dirs as f64).powf(1.0 / depth as f64).ceil() as usize).max(1);

    let mut frontier = vec![root.to_path_buf()];
    'outer: for _level in 0..depth {
        let mut next_frontier = Vec::new();
        for parent in &frontier {
            for b in 0..branch {
                if all_dirs.len() >= num_dirs {
                    break 'outer;
                }
                let child = parent.join(format!("d{b}"));
                std::fs::create_dir_all(&child).with_context(|| format!("创建目录失败: {}", child.display()))?;
                for f in 0..files_per_dir {
                    std::fs::write(child.join(format!("f{f}.txt")), b"x").with_context(|| format!("创建文件失败: {}", child.display()))?;
                }
                all_dirs.push(child.clone());
                next_frontier.push(child);
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }
    Ok(all_dirs)
}

/// 首/中/尾各取几个采样点，最多 9 个（避免哨兵太多把这个脚本本身的运行时间拖太长——
/// 每个哨兵都要真的等一次超时窗口，超时的哨兵尤其贵）。
fn pick_sample_indices(len: usize) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let candidates = [0, len / 8, len / 4, len * 3 / 8, len / 2, len * 5 / 8, len * 3 / 4, len * 7 / 8, len - 1];
    let mut seen = std::collections::HashSet::new();
    candidates.into_iter().filter(|i| *i < len && seen.insert(*i)).collect()
}

fn pretty_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).ok().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_else(|| path.to_string_lossy().to_string())
}

struct Args {
    num_dirs: usize,
    depth: usize,
    files_per_dir: usize,
    canary_timeout: Duration,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut num_dirs = 4311usize;
        let mut depth = 8usize;
        let mut files_per_dir = 1usize;
        let mut canary_timeout_secs = 8u64;

        let raw: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < raw.len() {
            let (flag, val) = match raw[i].as_str() {
                "--num-dirs" | "--depth" | "--files-per-dir" | "--canary-timeout-secs" => {
                    let val = raw.get(i + 1).with_context(|| format!("{} 缺少值", raw[i]))?.clone();
                    (raw[i].clone(), val)
                }
                other => anyhow::bail!("未知参数: {other}"),
            };
            match flag.as_str() {
                "--num-dirs" => num_dirs = val.parse().context("--num-dirs 应该是整数")?,
                "--depth" => depth = val.parse().context("--depth 应该是整数")?,
                "--files-per-dir" => files_per_dir = val.parse().context("--files-per-dir 应该是整数")?,
                "--canary-timeout-secs" => canary_timeout_secs = val.parse().context("--canary-timeout-secs 应该是整数")?,
                _ => unreachable!(),
            }
            i += 2;
        }

        Ok(Self { num_dirs, depth, files_per_dir, canary_timeout: Duration::from_secs(canary_timeout_secs) })
    }
}
