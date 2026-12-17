//! bundle negotiation 的本地半边（docs/client/03「git bundle negotiation」①~③）——
//! 与 runner 的交互（④ POST git-bundle、⑤ POST git-base 及其重试/降级决策树）是编排逻辑，
//! 这里只管"本地能独立算清楚、不需要网络往返"的部分：过滤 runner 已知的 tips、判断要不要
//! 推送、真正调 git 打包 bundle。

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;

use super::git::run_git_in;

const NEGOTIATE_TIMEOUT: Duration = Duration::from_secs(10);
/// `git cat-file --batch-check` 批处理查询超时。单次启动处理数千条 OID 正常在百毫秒级，
/// 保留宽松上限以兼容 Windows 杀毒扫描抖动，同时防止异常挂死无界阻塞。
const BATCH_CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// `git bundle create` 对大仓库可能是分钟级（docs 提到 acme-app 全量 bundle 7.6G），给一个
/// 宽松上限——这是加速层，不该比它想加速的全量 tar 更容易因为超时判死。
const BUNDLE_CREATE_TIMEOUT: Duration = Duration::from_secs(600);

pub async fn head_commit(repo_dir: &Path) -> Result<String> {
    let out = run_git_in(repo_dir, &["rev-parse", "HEAD"], NEGOTIATE_TIMEOUT).await?;
    Ok(out.trim().to_string())
}

/// docs②「T' = { t ∈ T | git cat-file -e t 本地存在 }」——**不能对不存在的对象调
/// `run_git_in`**：`git cat-file -e` 对不存在的对象是一个正常的非零退出（"不存在"是合法
/// 答案，不是异常），`run_git_in` 把非零退出当错误处理，会把这个正常情况错误地传播成 Err。
/// 这里直接跑子进程、只看退出码，不复用 `run_git_in` 那套"非零退出即 Err"的语义。
#[cfg(test)]
async fn object_exists(repo_dir: &Path, oid: &str) -> Result<bool> {
    let status = tokio::process::Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["cat-file", "-e", oid])
        // 只检查本地对象库，禁止在 partial clone（promisor）下向远端触发按需拉取。
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .with_context(|| format!("执行 git cat-file -e {oid} 失败"))?;
    Ok(status.success())
}

fn batch_check_command(repo_dir: &Path) -> tokio::process::Command {
    // ⚠️ 固定使用 `%(objecttype)` 输出：存在对象恒输出单个英文类型词（commit/tag/tree/blob），
    // 不受 locale 翻译影响；OID 一律走 stdin，绝不进 argv（避免 Windows 32K 命令行上限）。
    //
    // 🔴 必须设置 `GIT_NO_LAZY_FETCH=1`（而不用 `--no-lazy-fetch` CLI 参数，使 Git 2.38+ 原生
    // 禁用按需拉取，Git < 2.38 安全忽略而不报 unknown option）：
    // 在启用 Git partial clone（`remote.<name>.promisor=true`）的仓库中，不禁用 lazy-fetch 时，
    // `cat-file --batch-check` 遇到本地缺失的远端 tip 会逐个向 `origin` 发起 promisor 联网
    // 拉取，不仅会撞穿 60s `BATCH_CHECK_TIMEOUT` 导致同步失败，还会在 `.git/objects/pack/`
    // 堆积大量碎 pack 与被超时强杀残留的 `tmp_pack_*`。
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-C")
        .arg(repo_dir)
        .args(["cat-file", "--batch-check=%(objecttype)"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true);
    command
}

/// docs②：过滤掉本地不认识的 tip——force push 分叉之后，runner 报的某个 tip 本地可能已经
/// 没有对应的 commit 了，这类 tip 不能拿来算 `--not`（用了会让 `git bundle create` 直接
/// 因为找不到该 rev 而失败），docs 原话"过滤掉本地不认识的（force push 分叉自动处理）"。
///
/// 使用单次 `git cat-file --batch-check=%(objecttype)` 批处理（经 stdin 喂入去重后的 OID），
/// 避免在 Windows 上串行拉起上千次 `git.exe` 导致耗时数十分钟并撞穿 capability TTL。
pub async fn known_locally(repo_dir: &Path, remote_tips: &HashMap<String, String>) -> Result<Vec<String>> {
    known_locally_with_env(repo_dir, remote_tips, &[]).await
}

async fn known_locally_with_env(
    repo_dir: &Path,
    remote_tips: &HashMap<String, String>,
    extra_env: &[(&str, &str)],
) -> Result<Vec<String>> {
    // 先过滤含空白/换行的异常 OID（避免破坏 --batch-check 行协议），再按 BTreeSet 去重排序。
    let candidates: Vec<&str> = remote_tips
        .values()
        .map(String::as_str)
        .filter(|oid| !oid.is_empty() && !oid.bytes().any(|b| b.is_ascii_whitespace()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let payload = candidates.join("\n") + "\n";
    let mut child = apply_extra_env(batch_check_command(repo_dir), extra_env)
        .spawn()
        .context("启动 git cat-file --batch-check 子进程失败")?;

    let stdin = child.stdin.take();
    let (fed, waited) = tokio::join!(
        feed_stdin(stdin, Some(payload), "git cat-file --batch-check"),
        tokio::time::timeout(BATCH_CHECK_TIMEOUT, child.wait_with_output()),
    );
    let output = waited
        .context("git cat-file --batch-check 超时")?
        .context("等待 git cat-file --batch-check 子进程失败")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git cat-file --batch-check 失败（退出码 {:?}）: {}", output.status.code(), stderr.trim());
    }
    fed.context("向 git cat-file --batch-check 写入 OID 列表失败")?;

    let stdout = std::str::from_utf8(&output.stdout).context("git cat-file --batch-check 输出包含非 UTF-8 字符")?;
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != candidates.len() {
        bail!(
            "git cat-file --batch-check 输出行数（{}）与请求 OID 数（{}）不一致",
            lines.len(),
            candidates.len()
        );
    }

    let mut known = Vec::new();
    for (oid, line) in candidates.into_iter().zip(lines) {
        if matches!(line, "commit" | "tag" | "tree" | "blob") {
            known.push(oid.to_string());
        }
    }
    Ok(known)
}

/// docs③：`HEAD` 已经在 runner 已知的 tips 集合里 → 不需要推送 bundle，直接跳到
/// git-base 请求即可（runner 早就有这个 commit 了）。
pub fn head_already_known(head: &str, remote_tips: &HashMap<String, String>) -> bool {
    remote_tips.values().any(|v| v == head)
}

/// #33：`create_bundle` 的两种正常结局——"真的打出了一个 bundle 文件"和"HEAD 可达的
/// 一切远端早就有了，压根没有东西需要打包"。后者**不是失败**，只是"没有产出"，用返回值
/// 类型直接表达这个语义，不是让调用方靠 downcast 一个错误类型才能识别出"这其实不是错误"
/// ——`create_bundle` 只有 `orchestrate.rs::push_bundle` 一处调用者，改返回类型不会牵连
/// 到本文件之外的任何代码，不需要 #28 那种"不能改签名，只能用类型化 marker error 掺进
/// `anyhow::Result` 再 downcast"的迂回做法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleCreateOutcome {
    /// `output_path` 处真的落了一个 bundle 文件，调用方应该照常上传它。
    Created,
    /// `git bundle create` 判定没有新提交可打包（经 `git rev-list --max-count=1` 确认范围为空）
    /// ——HEAD 可达的所有提交都已经被 `exclude_tips` 覆盖，没有产出任何文件。语义上等价于
    /// "这次推送已经完成"（远端早就有了），调用方应该直接跳过推送这一步，不是把它当错误处理。
    NothingToBundle,
}

fn exclude_tips_stdin_payload(exclude_tips: &[String]) -> Option<String> {
    if exclude_tips.is_empty() {
        None
    } else {
        // ⚠️ 每行必须是 `^<sha>`（rev-list 的显式否定形式），**不是裸 sha**：
        // 配 `--stdin` 时裸 sha 会被当成"要包含的 rev"（排除静默失效），见 `create_bundle` 文档。
        Some(exclude_tips.iter().map(|t| format!("^{t}")).collect::<Vec<_>>().join("\n") + "\n")
    }
}

async fn feed_stdin(stdin: Option<tokio::process::ChildStdin>, payload: Option<String>, desc: &str) -> Result<()> {
    if let (Some(mut sink), Some(text)) = (stdin, payload) {
        sink.write_all(text.as_bytes()).await.with_context(|| format!("把 --not 列表写进 {desc} 的 stdin 失败"))?;
        sink.shutdown().await.with_context(|| format!("关闭 {desc} 的 stdin 失败"))?;
    }
    Ok(())
}

fn apply_extra_env(mut command: tokio::process::Command, extra_env: &[(&str, &str)]) -> tokio::process::Command {
    if !extra_env.is_empty() {
        command.envs(extra_env.iter().copied());
    }
    command
}

fn git_stdin_command(repo_dir: &Path, base_args: &[&str], has_exclude_tips: bool) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command.arg("-C").arg(repo_dir).args(base_args);
    if has_exclude_tips {
        command.arg("--stdin");
    }
    // ⚠️ `kill_on_drop(true)` 是 `BUNDLE_CREATE_TIMEOUT` 能真的兜住子进程的**唯一**依据：
    // `tokio::time::timeout` 超时后只是丢掉 `wait_with_output` 的 future，**不会**去杀子进程
    // ——没有它，一个卡住的 `git` 子进程会一直活着跑下去，那个 600s 的"超时"就变成了
    // 只放弃等待、不放弃进程。
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).stdin(std::process::Stdio::piped()).kill_on_drop(true);
    command
}

/// `git bundle create` 的**完整**命令构造——argv（含 `-C <repo>` 与输出路径）、stdio、
/// `kill_on_drop` 一次配齐，返回一个**可以直接 `.spawn()`** 的 `Command`。
///
/// 把"这条命令长什么样"从"怎么把它跑起来"里拆出来，是为了**可测**：回归测试因此能在
/// **任何平台、不 spawn** 的前提下直接看 argv（`cmd.as_std().get_args()`）——这是这个缺陷
/// 唯一一条在 CI（Linux/macOS）上也有效的防线，理由见 `create_bundle` 的文档。
///
/// 🔴 **本函数唯一的不变量：`exclude_tips` 的元素一个都不许出现在 argv 里。**
/// 它只参与一个判断——"要不要加 `--stdin`"；真正的排除项全部写在 stdin 里
/// （`^<sha>` 逐行喂，为什么必须走 stdin 而不是进 argv，见 `create_bundle` 的文档）。
///
/// 🔴 **stdio 与 `kill_on_drop` 也放在这里，不是随手挪过来的——它是结构性的。**
/// 这条命令有**两个**可能被污染的位置：**构造器**（本函数）和**调用点**（`create_bundle` 里
/// helper 与 `spawn()` 之间）。而下面 A/B 两个 argv 测试**只能看见构造器**。
/// 实测过的绕过法：在调用点补一行
/// `command.args(exclude_tips.iter().map(|t| format!("^{t}")))`
/// ——**A 绿、B 绿、Linux/macOS 上所有测试全绿**，而 Windows 的 argv 又回到 5 万字符、
/// **缺陷原样回来**（渲染用的 `^<sha>` 与 stdin 那条语义完全等价，所以连 header 的
/// prerequisite 断言也照样过）。
/// ⇒ 把 stdio 也收进来之后，`create_bundle` 那边只剩**一条表达式**，**没有 `let mut command`
/// 可以顺手 `.args(…)`**：要塞东西必须先把那一句**改写成两句**，那是一个**显式动作**
/// （§㊽ 的判据：不是"记得别犯"，而是"更难犯"）。
/// ⚠️ **诚实边界（本轮实测，不是推测）**：这是"更难犯"，**不是"不可能犯"**。收窄之后我又
/// 跑了一次同样的绕过——把 `create_bundle` 里那句改写成两句再 `.args(…)`
/// ⇒ **44 passed / 0 failed，全绿**：洞仍然在，只是现在需要**两个显式动作**才能造出来。
/// 真正堵死需要 stub 一个 `git` 把 argv 落盘（而本函数写死了 `Command::new("git")`，
/// 测试只能改进程级 `PATH`，那会与其它会 spawn git 的测试并发打架）。代价不划算，故止步于此。
fn bundle_create_command(repo_dir: &Path, output_str: &str, exclude_tips: &[String]) -> tokio::process::Command {
    git_stdin_command(repo_dir, &["bundle", "create", output_str, "HEAD"], !exclude_tips.is_empty())
}

/// 构造 `git rev-list --max-count=1 HEAD [--stdin]` 命令，用于在 `git bundle create` 失败后
/// 用机器接口独立确认 revision range 是否为空（不依赖人类语言的 stderr 文案）。
/// 同样遵循 `exclude_tips` 绝不进 argv 的不变量。
fn rev_list_empty_check_command(repo_dir: &Path, exclude_tips: &[String]) -> tokio::process::Command {
    let mut command = git_stdin_command(repo_dir, &["rev-list", "--max-count=1", "HEAD"], !exclude_tips.is_empty());
    // 仅根据本地已知 tips 检查 revision range 是否为空，禁止在 partial clone 下触发 promisor 联网拉取。
    command.env("GIT_NO_LAZY_FETCH", "1");
    command
}

/// 用 `git rev-list --max-count=1`（plumbing 机器接口）严格确认 `HEAD --not <exclude_tips>` 是否为空。
/// 严格 fail-closed：只有子进程成功退出、stdin 完整喂完、且 stdout 没有任何提交输出时才返回 `true`；
/// 非仓库、无 HEAD、对象缺失、写入 stdin 失败或超时等任何异常一律返回 `false`。
async fn is_revision_range_empty(repo_dir: &Path, exclude_tips: &[String], extra_env: &[(&str, &str)]) -> bool {
    let Ok(mut child) = apply_extra_env(rev_list_empty_check_command(repo_dir, exclude_tips), extra_env).spawn() else {
        return false;
    };
    let stdin = child.stdin.take();
    let payload = exclude_tips_stdin_payload(exclude_tips);
    let (fed, waited) = tokio::join!(
        feed_stdin(stdin, payload, "git rev-list"),
        tokio::time::timeout(BUNDLE_CREATE_TIMEOUT, child.wait_with_output()),
    );
    let Ok(Ok(output)) = waited else {
        return false;
    };
    output.status.success() && fed.is_ok() && output.stdout.iter().all(|b| b.is_ascii_whitespace())
}

/// docs③：`T'` 为空 = 自包含全量 bundle——`--not` 不带任何参数时，`git bundle create`
/// 产出一个从空历史到 `HEAD` 的完整 bundle，语义天然正确，不需要特判"是不是第一次推"。
///
/// #33：**HEAD 不是任何 ref 的 tip 时**（checkout 到历史中间某个 commit——逐提交回放的
/// 常态，也是"切到旧 commit 再构建"的日常场景），`known_locally` 可能把远端**全部**
/// tip 都判成本地已知（远端确实全都有），于是 `HEAD --not <全部 tip>` 这个 revision
/// range 本身就是空的——HEAD 可达的提交早就被某个 tip 完全覆盖了，只是 HEAD 自己碰巧不
/// 等于任何一个 tip。git 会正确地拒绝创建一个空 bundle（`exit 128`）——这不是错误，
/// 是"远端已经有全部所需内容"这一事实的另一种表达，语义上应该等价于
/// `head_already_known=true` 命中时的效果。
///
/// **不匹配 git 的人类语言 stderr 文案（如英文 `"Refusing to create empty bundle"`）**——
/// 2026-11-23 真机报告 `rpt_45t9jY3xZcav` 实测在中文 locale 下 git 输出
/// `"致命错误：不能创建空的归档包。"`，英文字符串匹配当场失效并误中断构建。
/// 改为只在 `git bundle create` 失败后调用 `git rev-list --max-count=1 HEAD --stdin`
/// 确认 revision range 是否确实为空：正常打包零额外开销，与用户 locale 完全解耦，
/// 且真正的失败仍原样保留用户本机语言的 git stderr。
///
/// 🔴 **排除项一律走 stdin，绝不拼进 argv。**
///
/// Windows 的 `CreateProcess` 命令行上限是 **32,767 字符**，每个 sha 占 41 字符
/// （40 hex + 分隔符）⇒ **约 800 个 tip 就顶破**，`Command::spawn` 当场失败
/// （`os error 206` = `ERROR_FILENAME_EXCED_RANGE`，报错文案"文件名或扩展名太长"）。
/// 而 tip 数量 = runner 上报、且本地也存在的 ref 数 —— **由对端仓库决定，我们控制不了**
/// （acme-app 实测在数百~数千量级）。Linux/macOS 的 `ARG_MAX` 约 2MB，同一条命令在那边
/// **永远不会**触发 ⇒ **这是 Windows 独有的缺陷**：
/// 2026-09-15 在真机 Windows client 上实测，修好浅克隆后第一次真正走 git 基线就撞上它
/// （`os error 206`，job 直接放弃）。走 stdin 之后命令行长度与 tip 数量**解耦**
/// （`git rev-list` 支持从 stdin 读 rev）。
///
/// ⚠️ **stdin 里每一行必须是 `^<sha>`（rev-list 的显式否定形式），不是裸 sha。**
/// 实测（git 2.42）**裸 sha 配 `--stdin` 会被当成"要包含的 rev"**，排除静默失效——
/// git 照常退出 0、照常产出一个合法 bundle，只是排除一个都没生效（等价于全量）。
/// 本模块的 `create_bundle_with_exclude_tips_records_the_excluded_commit_as_a_bundle_prerequisite`
/// 就是靠读 bundle header 的 prerequisite 行（`-<sha> ...`）把第一版这个错误当场抓住的
/// ——**只看 exit code 和 `bundle verify` 分辨不出来**（两者在"排除生效"与"排除被忽略"
/// 下完全同形）。
///
/// ⚠️ **超时能真的兜住这个子进程，靠的是下面 `kill_on_drop(true)` 那一行**：
/// `tokio::time::timeout` 超时后只是丢掉 `wait_with_output` 的 future，**不会**去杀子进程
/// ——没有 `kill_on_drop` 的话，一个卡住的 `git bundle create` 会一直活着跑下去，
/// 那个 600s 的"超时"就变成了只放弃等待、不放弃进程。
pub async fn create_bundle(repo_dir: &Path, output_path: &Path, exclude_tips: &[String]) -> Result<BundleCreateOutcome> {
    create_bundle_with_env(repo_dir, output_path, exclude_tips, &[]).await
}

async fn create_bundle_with_env(
    repo_dir: &Path,
    output_path: &Path,
    exclude_tips: &[String],
    extra_env: &[(&str, &str)],
) -> Result<BundleCreateOutcome> {
    let output_str = output_path.to_str().context("bundle 输出路径包含非 UTF-8 字符")?;
    // 🔴 下面这一句**刻意压成一条表达式**：中间不留 `let mut command`，调用点就没有"顺手
    // 改 argv"的位置——理由与实测绕过法见 `bundle_create_command` 的文档。
    let mut child = apply_extra_env(bundle_create_command(repo_dir, output_str, exclude_tips), extra_env)
        .spawn()
        .context("启动 git bundle create 子进程失败")?;

    // 喂 stdin 必须与 `wait_with_output` **并发**：tip 列表可能远大于管道缓冲区，而
    // `git bundle create` 要读完整个 rev 列表才开始打包 ⇒ 串行"先写完再等"会死锁。
    let stdin = child.stdin.take();
    let payload = exclude_tips_stdin_payload(exclude_tips);
    let (fed, waited) = tokio::join!(
        feed_stdin(stdin, payload, "git bundle create"),
        tokio::time::timeout(BUNDLE_CREATE_TIMEOUT, child.wait_with_output()),
    );
    let output = waited.context("git bundle create 超时")?.context("等待 git bundle create 子进程失败")?;
    if output.status.success() {
        // git 成功了，但 stdin 可能没喂完 —— 那它少拿到几个 `--not`，打出来的是一个
        // **更大**的 bundle。**这不是失败，是静默劣化**（多发对象，接收方照样能用），
        // 所以这一条必须单独响。反过来，git 失败时【优先报 git 自己的 stderr】：喂 stdin
        // 失败多半只是 git 早退的副作用（EPIPE），报那个会把真正的原因盖掉。
        fed.context("git bundle create 成功了，但 --not 列表没有完整喂进去——产物是个更【大】的 bundle（静默劣化）")?;
        return Ok(BundleCreateOutcome::Created);
    }
    if is_revision_range_empty(repo_dir, exclude_tips, extra_env).await {
        return Ok(BundleCreateOutcome::NothingToBundle);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(anyhow::anyhow!("git bundle create 失败（退出码 {:?}）: {}", output.status.code(), stderr.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-bundle-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output =
            StdCommand::new("git").arg("-C").arg(dir).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(output.status.success(), "git {args:?} 应该成功: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit(dir: &Path, file: &str, msg: &str) -> String {
        std::fs::write(dir.join(file), msg).unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", msg]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn init_repo(name: &str) -> std::path::PathBuf {
        let dir = temp_dir(name);
        git(&dir, &["init", "-q"]);
        dir
    }

    #[tokio::test]
    async fn head_commit_returns_the_current_head_sha() {
        let dir = init_repo("head");
        let expected = commit(&dir, "a.txt", "hello");
        let head = head_commit(&dir).await.expect("head_commit 不应失败");
        assert_eq!(head, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn object_exists_distinguishes_real_and_bogus_oids() {
        let dir = init_repo("object-exists");
        let real = commit(&dir, "a.txt", "hello");
        assert!(object_exists(&dir, &real).await.expect("不应失败"));
        assert!(!object_exists(&dir, "0000000000000000000000000000000000000000").await.expect("对不存在的对象也不应该报错，应该返回 false"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn known_locally_filters_out_tips_the_local_repo_does_not_have() {
        let dir = init_repo("known-locally");
        let known = commit(&dir, "a.txt", "hello");

        let mut remote_tips = HashMap::new();
        remote_tips.insert("refs/forge/dev_a".to_string(), known.clone());
        remote_tips.insert("refs/forge/dev_b".to_string(), "1111111111111111111111111111111111111111".to_string());

        let result = known_locally(&dir, &remote_tips).await.expect("不应失败");
        assert_eq!(result, vec![known], "只有本地真的有的那个 commit 应该保留，另一个（force push 分叉后本地没有的）应该被过滤掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_check_command_argv_is_fixed_and_uses_stdin() {
        let dir = Path::new("/nonexistent-repo-for-argv-check");
        let args = args_of(&batch_check_command(dir));
        assert_eq!(args, ["-C", "/nonexistent-repo-for-argv-check", "cat-file", "--batch-check=%(objecttype)"]);
    }

    #[tokio::test]
    async fn known_locally_returns_empty_without_spawning_git_when_remote_tips_empty() {
        let remote_tips = HashMap::new();
        let result = known_locally(Path::new("/nonexistent-repo-for-empty-tips"), &remote_tips)
            .await
            .expect("空 remote_tips 不应启动子进程，应直接返回空集合");
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn known_locally_deduplicates_identical_oids() {
        let dir = init_repo("known-locally-dedup");
        let known = commit(&dir, "a.txt", "hello");

        let mut remote_tips = HashMap::new();
        remote_tips.insert("refs/heads/main".to_string(), known.clone());
        remote_tips.insert("refs/forge/dev_a".to_string(), known.clone());
        remote_tips.insert("refs/tags/v1".to_string(), known.clone());

        let result = known_locally(&dir, &remote_tips).await.expect("去重查询不应失败");
        assert_eq!(result, vec![known]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn known_locally_handles_large_tip_set_in_single_batch() {
        let dir = init_repo("known-locally-large-batch");
        let c1 = commit(&dir, "a.txt", "one");
        let c2 = commit(&dir, "b.txt", "two");

        let mut remote_tips = HashMap::new();
        remote_tips.insert("refs/heads/main".to_string(), c2.clone());
        remote_tips.insert("refs/forge/prev".to_string(), c1.clone());
        remote_tips.insert("refs/forge/dup".to_string(), c1.clone());
        for i in 0..1497usize {
            let fake = format!("{i:040x}");
            remote_tips.insert(format!("refs/heads/missing_{i}"), fake);
        }

        let result = known_locally(&dir, &remote_tips).await.expect("1500 条 tips 批量查询不应失败或死锁");
        let mut expected = vec![c1, c2];
        expected.sort();
        assert_eq!(result, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn known_locally_skips_malformed_oids_with_whitespace_or_newlines() {
        let dir = init_repo("known-locally-malformed-oids");
        let known = commit(&dir, "a.txt", "hello");

        let mut remote_tips = HashMap::new();
        remote_tips.insert("refs/valid".to_string(), known.clone());
        remote_tips.insert("refs/empty".to_string(), "".to_string());
        remote_tips.insert("refs/lf".to_string(), format!("{known}\n{known}"));
        remote_tips.insert("refs/crlf".to_string(), format!("{known}\r\n0000"));
        remote_tips.insert("refs/space".to_string(), format!("{known} extra"));

        let result = known_locally(&dir, &remote_tips).await.expect("非法 OID 应被安全过滤而不破坏行对齐");
        assert_eq!(result, vec![known]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn known_locally_works_under_chinese_locale() {
        let dir = init_repo("known-locally-zh-locale");
        let known = commit(&dir, "a.txt", "hello");

        let mut remote_tips = HashMap::new();
        remote_tips.insert("refs/forge/dev_a".to_string(), known.clone());
        remote_tips.insert("refs/forge/dev_b".to_string(), "1111111111111111111111111111111111111111".to_string());

        let zh_env = &[("LC_ALL", "zh_CN.UTF-8"), ("LANG", "zh_CN.UTF-8"), ("LANGUAGE", "zh_CN")];
        let result = known_locally_with_env(&dir, &remote_tips, zh_env)
            .await
            .expect("中文 locale 下批量查询不应失败");
        assert_eq!(result, vec![known]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn known_locally_fails_on_non_git_directory() {
        let dir = temp_dir("known-locally-non-git");
        let mut remote_tips = HashMap::new();
        remote_tips.insert("refs/heads/main".to_string(), "1111111111111111111111111111111111111111".to_string());

        let err = known_locally(&dir, &remote_tips)
            .await
            .expect_err("在非 git 目录上执行 known_locally 必须返回 Err，不能静默返回空数组");
        let message = format!("{err:#}");
        assert!(message.contains("git cat-file --batch-check 失败"), "实际错误: {message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn head_already_known_checks_membership_by_value_not_key() {
        let mut tips = HashMap::new();
        tips.insert("refs/forge/dev_a".to_string(), "abc123".to_string());
        assert!(head_already_known("abc123", &tips));
        assert!(!head_already_known("def456", &tips));
    }

    #[tokio::test]
    async fn create_bundle_self_contained_when_no_exclude_tips_produces_a_valid_bundle() {
        let dir = init_repo("bundle-self-contained");
        commit(&dir, "a.txt", "hello");
        let bundle_path = dir.join("out.bundle");

        create_bundle(&dir, &bundle_path, &[]).await.expect("自包含 bundle 构造不应失败");
        assert!(bundle_path.exists());

        // `git bundle verify` 是判断这个 bundle 本身是不是合法、自洽的权威方式——不是
        // 只看文件存在就当成功。
        let status = StdCommand::new("git").arg("-C").arg(&dir).args(["bundle", "verify", bundle_path.to_str().unwrap()]).status().unwrap();
        assert!(status.success(), "自包含 bundle 应该能通过 git bundle verify");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bundle 文件的文本头部（`PACK` 二进制段之前）会为每个 `--not` 排除的 tip 记一行
    /// `-<sha> ...`（"prerequisite"，接收方被假定已经有这个 commit）——这是 `--not` 到底
    /// 有没有真的生效的**直接**证据，比"fetch 能不能成功"更精确：下面
    /// `create_bundle_with_exclude_tips_produces_an_incremental_bundle_that_applies_cleanly`
    /// 那条测试第一次改好之后，我发现即使故意让 `--not` 完全失效（永远不传给 git），fetch
    /// 测试依然会通过——因为一个自包含全量 bundle 本来就是"不多不少"结果的超集，接收方
    /// 已经有的对象 git 会自动跳过，最终状态看起来完全正确，只是浪费了传输量。
    /// **单看"结果对不对"测不出"是不是真的增量"，必须直接看 bundle header 里有没有这行**。
    #[tokio::test]
    async fn create_bundle_with_exclude_tips_records_the_excluded_commit_as_a_bundle_prerequisite() {
        let dir = init_repo("bundle-prerequisite");
        let base = commit(&dir, "a.txt", "base");
        commit(&dir, "b.txt", "head");

        let full_path = dir.join("full.bundle");
        create_bundle(&dir, &full_path, &[]).await.expect("自包含 bundle 构造不应失败");
        let full_header = bundle_header_text(&full_path);
        assert!(!full_header.lines().any(|l| l.starts_with('-')), "自包含 bundle 不应该有任何 prerequisite 行，实际 header:\n{full_header}");

        let incr_path = dir.join("incr.bundle");
        create_bundle(&dir, &incr_path, std::slice::from_ref(&base)).await.expect("增量 bundle 构造不应失败");
        let incr_header = bundle_header_text(&incr_path);
        let expected_line = format!("-{base}");
        assert!(
            incr_header.lines().any(|l| l.starts_with(&expected_line)),
            "增量 bundle 的 header 应该记一行 -{base}（prerequisite），证明 --not 真的把这个 commit 排除掉了，实际 header:\n{incr_header}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 取一条**尚未 spawn** 的命令的 argv，转成可直接比较的字符串。
    /// `Command::get_args()` 是 std 稳定 API——**不需要 spawn、不需要 Windows**，这正是下面那条
    /// 承重断言能跑在 CI 上的原因。
    fn args_of(cmd: &tokio::process::Command) -> Vec<String> {
        cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    /// 🔴 **承重防线 A：argv 与 tip 数量【无关】。**
    ///
    /// 形态：`1 个 tip` 与 `1200 个 tip` 的 argv 必须**逐字相同**。tip 走 stdin ⇒ argv 里不该有
    /// 任何东西随 tip 数量变化。抓的是「**随数量变化**」这一类渲染：裸 sha、`^<sha>`、
    /// 整张列表 `join` 成一个 token、`--not=<sha>`（前三种实测过，全部变红）。
    ///
    /// 🔴 **本测试与 `bundle_create_command_argv_is_exactly_the_expected_form`（防线 B）
    /// 覆盖【不同的错误类】，不是重复防线，两条都不能删**（§㊾ 的形状）。
    /// **实测反例**（另一人用探针打出、我在真实实现上复现过）：把**只有第一条** tip 拼进 argv
    /// ——`1 个 tip` 与 `1200 个 tip` 的 argv **完全相同**（都是那一条 sha）⇒ **本测试一条都不炸**，
    /// 只有防线 B 能抓住它（它红时的原文：`left: [… "--stdin", "8cb9507d…"]` / `right: [… "--stdin"]`）。
    /// ⇒ **任何"这两条看起来重复、精简掉一条"的提议都要拒绝**；删了 B，那种形态就回来了。
    ///
    /// 两个测试**刻意分开**：合在一起时 A 先红会把 B 挡在后面（§107 的"被上游断言截住"），
    /// 于是"B 到底抓不抓得住那个形态"这个问题根本没被问到——而输出（红）和真的测到了同形。
    #[test]
    fn bundle_create_command_argv_is_independent_of_the_tip_list() {
        let dir = init_repo("bundle-argv-independent");
        let base = commit(&dir, "a.txt", "base");
        let head = commit(&dir, "b.txt", "head");

        // 两个**互不相同**的真 sha 打头，其余凑够条目数——argv 长度只与【条目数】有关。
        let mut tips = vec![base.clone(), head.clone()];
        let filler = 1200 - tips.len();
        tips.extend(vec![base.clone(); filler]);
        assert!(tips.len() * 41 > 32_767, "构造前提：这组 tip 拼进 argv 必须超过 Windows 上限（{} 字符）", tips.len() * 41);

        let one = args_of(&bundle_create_command(&dir, "out.bundle", &tips[..1]));
        let many = args_of(&bundle_create_command(&dir, "out.bundle", &tips));

        // 先打原始事实、再打结论（§㊺：只打结论的话，探针坏了永远不会被发现）。
        assert_eq!(one, many, "argv 必须与 tip 数量无关——tip 一律走 stdin。1 个 tip 的实际 argv: {one:?}；1200 个 tip 的实际 argv: {many:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 **承重防线 B：argv 的【精确形态】。**
    ///
    /// 钉住顺序、输出路径、以及"**没有多余项**"——只查"存在/不存在"是不够的：一个漏掉输出路径、
    /// 多带 `--all`、或**多塞了第一条 tip** 的 argv 都能满足存在性检查。
    ///
    /// 🔴 **与防线 A 覆盖相反的错误类**（见 A 的文档）：A 抓"随数量变化"，B 抓"**数量无关但内容
    /// 不对**"。**实测**：把只有第一条 tip 拼进 argv 时 A 一条都不炸、**只有 B 炸**。
    /// ⇒ 两条都在，才同时覆盖"数量维度"和"内容维度"。
    #[test]
    fn bundle_create_command_argv_is_exactly_the_expected_form() {
        let dir = init_repo("bundle-argv-exact");
        let base = commit(&dir, "a.txt", "base");
        let many = vec![base.clone(); 1200];
        assert!(many.len() * 41 > 32_767, "构造前提：这组 tip 拼进 argv 必须超过 Windows 上限（{} 字符）", many.len() * 41);

        let args = args_of(&bundle_create_command(&dir, "out.bundle", &many));

        let dir_str = dir.to_str().expect("临时目录路径必须是 UTF-8");
        assert_eq!(args, ["-C", dir_str, "bundle", "create", "out.bundle", "HEAD", "--stdin"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 上面那条的对照面：tip 列表为空时**不能**加 `--stdin`——那时 stdin 里一个 rev 都没有，
    /// 喂给 git 等于喂了个空 rev 列表（自包含全量 bundle 这条路径不该多这一步）。
    #[test]
    fn bundle_create_command_omits_stdin_when_there_is_nothing_to_exclude() {
        let args = args_of(&bundle_create_command(Path::new("/nonexistent-repo"), "out.bundle", &[]));
        assert_eq!(args, ["-C", "/nonexistent-repo", "bundle", "create", "out.bundle", "HEAD"], "空排除列表不该带 --stdin");
    }

    /// 🔴 **Windows 命令行上限的【行为面】回归**（2026-09-15 在真机 Windows client 上实测到
    /// 的真缺陷）：1200 个 tip 驱动**真实的 `create_bundle`**，确认它不因 tip 数量而失败。
    ///
    /// ⚠️ **这条在 Linux/macOS 上没有判别力**（`ARG_MAX` 约 2MB，把 tip 拼回 argv 的实现照样
    /// 成功），真正拦住回归的是上面那条 argv 断言；这里补的是"真的跑起来之后不炸"。
    /// ⚠️ 它也**不**负责"每一条都被排除"——那件事在
    /// `create_bundle_excludes_every_tip_not_only_the_first` 里，那条的名字自解释。
    #[tokio::test]
    async fn create_bundle_accepts_a_tip_list_far_beyond_the_windows_command_line_limit() {
        let dir = init_repo("bundle-many-tips");
        let base = commit(&dir, "base.txt", "base");
        // ⚠️ HEAD 必须**不是**那个 tip：否则 `HEAD ^tip` 是个空 range，git 会拒绝产出空 bundle
        // （见 `create_bundle_reports_nothing_to_bundle_when_head_is_a_non_tip_commit_already_covered_by_a_tip`），
        // 这条测试就变成在测另一件事了。
        commit(&dir, "head.txt", "head");

        let many = vec![base.clone(); 1200];
        assert!(many.len() * 41 > 32_767, "构造前提：这组 tip 拼进 argv 必须超过 Windows 上限（{} 字符）", many.len() * 41);

        let path = dir.join("many.bundle");
        let outcome = create_bundle(&dir, &path, &many).await.expect("tip 的数量不能影响 create_bundle 的成败");
        assert_eq!(outcome, BundleCreateOutcome::Created, "1200 个 tip 之下必须真的打出 bundle，而不是退化成 NothingToBundle");

        let header = bundle_header_text(&path);
        assert!(header.lines().any(|l| l.starts_with('-')), "1200 个 tip 之下排除仍须生效（header 里至少得有一行 prerequisite），实际 header:\n{header}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 **排除项是【逐条】生效的，不是只排除第一条。**
    ///
    /// 这条断言是"只排除第一条"那类错误实现**唯一**的判别者（§㊸ 后半：实测过 mutation，只有它
    /// 变红），所以它**单独成一条、名字自解释**——它的重要性要写进**名字**，不能只写在旁边的
    /// doc 注释里：下一个为了改"命令行上限"那件事来动测试的人，光看名字根本不知道自己在拆什么。
    ///
    /// ⚠️ **两个 tip 必须互不覆盖，否则 git 自己会把其中一个归约掉**：实测过——若 `a` 是 `b` 的
    /// 祖先，`^a` 会被 `^b` 吸收，header 里**只剩一行** `-b`（不是缺陷，是 rev-list 的正常语义）。
    /// 所以这里用"两条支线 + merge"造出两个**同为 HEAD 父提交**的边界提交，它们各自都该出现。
    #[tokio::test]
    async fn create_bundle_excludes_every_tip_not_only_the_first() {
        let dir = init_repo("bundle-every-tip");
        let base = commit(&dir, "base.txt", "base");
        git(&dir, &["checkout", "-q", "-b", "line-a"]);
        let a = commit(&dir, "a.txt", "a");
        git(&dir, &["checkout", "-q", "-b", "line-b", &base]);
        let b = commit(&dir, "b.txt", "b");
        git(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "line-a"]);

        let path = dir.join("every.bundle");
        create_bundle(&dir, &path, &[a.clone(), b.clone()]).await.expect("两个 tip 的增量 bundle 构造不应失败");

        let header = bundle_header_text(&path);
        for tip in [&a, &b] {
            assert!(
                header.lines().any(|l| l.starts_with(&format!("-{tip}"))),
                "排除项 {tip} 必须真的生效（header 里要有它自己的 prerequisite 行）——只排除第一个 tip 的实现会在这里缺掉第二行，实际 header:\n{header}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bundle 文件的文本头部在遇到 `PACK` 二进制段之前结束——只读到那里为止，不把二进制
    /// pack 数据当文本解析（那样会产出乱码或直接 panic on invalid UTF-8）。
    fn bundle_header_text(path: &Path) -> String {
        let bytes = std::fs::read(path).unwrap();
        let pack_offset = bytes.windows(4).position(|w| w == b"PACK").unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..pack_offset]).to_string()
    }

    /// docs③"T' 为空 = 自包含全量"的对照面：exclude_tips 非空时产出的应该是**增量** bundle，
    /// 不含被排除的那个祖先 commit 已经有的内容——用"能否在一个只有该祖先 commit、**明确
    /// 没有** head 对象的仓库里 fetch 这个 bundle 成功"来验证，而不是只看文件变小了
    /// （体积不是权威判据，内容正确才是）。
    ///
    /// 【这条测试第一版有一个真实的自证陷阱，已修】最初用 `git push receiver HEAD` 往一个
    /// 非 bare 仓库推 HEAD 来"造出"接收方，但 `receive.denyCurrentBranch` 默认拒绝更新
    /// 当前签出分支——ref 更新被拒绝了，可**push 协议在拒绝 ref 更新之前已经把对象传过去
    /// 了**，导致接收方的对象库里其实偷偷已经有了 head 的全部对象，测试因此"碰巧"通过，
    /// 完全没有验证增量 bundle 本身对不对（哪怕 `create_bundle` 的 `--not` 排除逻辑整个是
    /// 假的，这条测试当时也会绿）。改法：接收方用 **bare** 仓库（没有"当前签出分支"这个
    /// 概念，push 不会被拒绝），只 push `base` 这一个 commit（不是 HEAD），并在 fetch 增量
    /// bundle **之前**显式断言接收方确实没有 head 的对象——把"测试前提是否成立"变成一条
    /// 真正会失败的断言，不是隐含假设。
    #[tokio::test]
    async fn create_bundle_with_exclude_tips_produces_an_incremental_bundle_that_applies_cleanly() {
        let dir = init_repo("bundle-incremental");
        let base = commit(&dir, "a.txt", "base");
        let head = commit(&dir, "b.txt", "head");
        let bundle_path = dir.join("incremental.bundle");

        create_bundle(&dir, &bundle_path, std::slice::from_ref(&base)).await.expect("增量 bundle 构造不应失败");

        // 接收方：bare 仓库，只灌了 base 这一个 commit（不是 HEAD），干净地代表
        // "runner 已经有 base，但还没有 head"这个真实场景。
        let receiver = temp_dir("bundle-incremental-receiver");
        let init_status = StdCommand::new("git").args(["init", "-q", "--bare", receiver.to_str().unwrap()]).status().unwrap();
        assert!(init_status.success());
        let push_status = StdCommand::new("git").arg("-C").arg(&dir).args(["push", receiver.to_str().unwrap(), &format!("{base}:refs/heads/main")]).status().unwrap();
        assert!(push_status.success(), "seeding push（只推 base）应该成功——bare 仓库没有 denyCurrentBranch 限制");

        // 前提校验：接收方此刻确实还没有 head 的对象——如果这一步失败，说明上面的 seeding
        // 出了问题（比如又不小心把 head 传过去了），后面的 fetch 断言就没有意义。
        assert!(!object_exists(&receiver, &head).await.expect("查询对象是否存在不应该失败"), "测试前提：接收方在 fetch 增量 bundle 之前不应该已经有 head 的对象");

        let fetch_status = StdCommand::new("git").arg("-C").arg(&receiver).args(["fetch", bundle_path.to_str().unwrap(), "HEAD:refs/heads/from-bundle"]).status().unwrap();
        assert!(fetch_status.success(), "增量 bundle 应该能在只有 base（缺 head）的仓库里干净 fetch 成功");
        let fetched_head = git(&receiver, &["rev-parse", "from-bundle"]);
        assert_eq!(fetched_head, head, "fetch 到的 commit 应该正好是 head，不多不少");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&receiver);
    }

    /// #33 核心回归——deploy-runner 真实环境复测发现的阻塞性 bug：HEAD 不是任何 ref 的
    /// tip（checkout 到历史中间某个 commit——逐提交回放的常态，也是"切到旧 commit 再
    /// 构建"的日常场景），但它的全部可达历史已经被某个 tip 完全覆盖时（`base` 是 `tip`
    /// 的祖先），`git bundle create HEAD --not <tip>` 这个 revision range 本身就是空的
    /// ——git 会正确地拒绝创建一个空 bundle，`create_bundle` 应该把这识别成
    /// `NothingToBundle`，不是把 "Refusing to create empty bundle" 当成真错误传播上去。
    #[tokio::test]
    async fn create_bundle_reports_nothing_to_bundle_when_head_is_a_non_tip_commit_already_covered_by_a_tip() {
        let dir = init_repo("bundle-empty-non-tip-head");
        let base = commit(&dir, "a.txt", "base");
        let tip = commit(&dir, "b.txt", "tip"); // 分支尖端，模拟远端已知的那个 tip
        git(&dir, &["checkout", "-q", "--detach", &base]); // HEAD 现在是历史中间的 commit，不是任何 ref 的 tip

        let bundle_path = dir.join("out.bundle");
        let outcome = create_bundle(&dir, &bundle_path, std::slice::from_ref(&tip)).await.expect("git bundle create 本身不应该报错——这是已知的正常场景，不是失败");
        assert_eq!(outcome, BundleCreateOutcome::NothingToBundle, "HEAD 的全部历史已经被 exclude_tips 覆盖时应该识别成 NothingToBundle，不是当错误往上传播");
        assert!(!bundle_path.exists(), "既然没有东西可打包，就不该有文件落盘");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #33 的反面：不能把范围扩大到掩盖真正的 `git bundle create` 失败——只精确匹配
    /// "Refusing to create empty bundle" 这句 stderr 文案，不是任何退出码 128 都当成
    /// "没关系"。在一个根本不是 git 仓库的目录里跑 `git bundle create`，会得到一个完全
    /// 不同的失败原因（"不是一个 git 仓库"之类），必须依然报错，不能被误判成
    /// `NothingToBundle` 悄悄放过。
    #[tokio::test]
    async fn create_bundle_still_reports_a_real_error_for_failures_that_are_not_the_empty_bundle_case() {
        let dir = temp_dir("bundle-real-failure"); // 没有 git init，不是一个仓库
        let bundle_path = dir.join("out.bundle");

        let result = create_bundle(&dir, &bundle_path, &[]).await;
        let err = result.expect_err("在一个根本不是 git 仓库的目录里，git bundle create 应该真的失败，不能被吞掉");
        let message = format!("{err:#}");
        assert!(!message.contains("Refusing to create empty bundle"), "这不是空 bundle 场景，不该被误判成 NothingToBundle: {message}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `rev_list_empty_check_command` 的 argv 承重防线：与 `bundle_create_command` 一样，
    /// tip 列表一律走 stdin，绝不进 argv（避免 Windows 32K 命令行上限）。
    #[test]
    fn rev_list_empty_check_command_argv_keeps_tips_out_of_argv() {
        let dir = init_repo("rev-list-argv");
        let base = commit(&dir, "a.txt", "base");
        let head = commit(&dir, "b.txt", "head");

        let mut tips = vec![base.clone(), head.clone()];
        let filler = 1200 - tips.len();
        tips.extend(vec![base.clone(); filler]);
        assert!(tips.len() * 41 > 32_767);

        let one = args_of(&rev_list_empty_check_command(&dir, &tips[..1]));
        let many = args_of(&rev_list_empty_check_command(&dir, &tips));
        assert_eq!(one, many, "rev-list 的 argv 必须与 tip 数量无关，1 tip: {one:?}, 1200 tips: {many:?}");

        let dir_str = dir.to_str().expect("临时目录路径必须是 UTF-8");
        assert_eq!(many, ["-C", dir_str, "rev-list", "--max-count=1", "HEAD", "--stdin"]);

        let empty = args_of(&rev_list_empty_check_command(&dir, &[]));
        assert_eq!(empty, ["-C", dir_str, "rev-list", "--max-count=1", "HEAD"], "空排除列表不该带 --stdin");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `rpt_45t9jY3xZcav` 真机事故回归（2026-11-23）：中文 locale 下 git 对空范围报错输出
    /// 本地化文案（如 `致命错误：不能创建空的归档包。`），不能再靠英文 `"Refusing to create empty bundle"`
    /// 识别，必须通过 `git rev-list` 机器接口照样正确识别成 `NothingToBundle`。
    #[tokio::test]
    async fn create_bundle_reports_nothing_to_bundle_under_chinese_locale() {
        let dir = init_repo("bundle-empty-zh-locale");
        let base = commit(&dir, "a.txt", "base");
        let tip = commit(&dir, "b.txt", "tip");
        git(&dir, &["checkout", "-q", "--detach", &base]);

        let zh_env = &[("LC_ALL", "zh_CN.UTF-8"), ("LANG", "zh_CN.UTF-8"), ("LANGUAGE", "zh_CN")];

        // 先用对照命令真实触发一次中文 locale 下的 `git bundle create` 失败并打印原始 stderr，
        // 证实测试前提在本机是否触发非英文错误文案（极简容器若缺中文翻译包则会回落英文，不强求翻译包存在）。
        let bundle_path = dir.join("out.bundle");
        let output_str = bundle_path.to_str().unwrap();
        let mut probe_child = apply_extra_env(bundle_create_command(&dir, output_str, std::slice::from_ref(&tip)), zh_env)
            .spawn()
            .unwrap();
        let probe_stdin = probe_child.stdin.take();
        let (probe_fed, probe_out) = tokio::join!(
            feed_stdin(probe_stdin, exclude_tips_stdin_payload(std::slice::from_ref(&tip)), "probe"),
            probe_child.wait_with_output()
        );
        probe_fed.unwrap();
        let probe_out = probe_out.unwrap();
        assert!(!probe_out.status.success(), "对照前提：空范围下 git bundle create 应当非 0 退出");
        let probe_stderr = String::from_utf8_lossy(&probe_out.stderr);
        eprintln!("对照 git bundle create 中文 locale 原始 stderr: {}", probe_stderr.trim());
        if probe_stderr.contains("致命错误") || probe_stderr.contains("归档包") {
            assert!(
                !probe_stderr.contains("Refusing to create empty bundle"),
                "中文翻译下不应再包含英文关键字: {probe_stderr}"
            );
        }

        let outcome = create_bundle_with_env(&dir, &bundle_path, std::slice::from_ref(&tip), zh_env)
            .await
            .expect("中文 locale 下空 bundle 也必须识别为 NothingToBundle，而不是当错误中断构建");
        assert_eq!(outcome, BundleCreateOutcome::NothingToBundle);
        assert!(!bundle_path.exists(), "既然没有东西可打包，就不该有文件落盘");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 反向边界：当 revision range 非空、而 `git bundle create` 因真实原因（例如输出路径父目录不存在）
    /// 失败时，`is_revision_range_empty` 必须返回 false 并将原始失败传播出去，绝不能吞掉真错误。
    #[tokio::test]
    async fn create_bundle_still_fails_when_range_is_non_empty_and_output_path_is_unwritable() {
        let dir = init_repo("bundle-nonempty-unwritable");
        let base = commit(&dir, "a.txt", "base");
        commit(&dir, "b.txt", "head");
        let missing_parent_bundle = dir.join("no-such-dir/out.bundle");

        let err = create_bundle(&dir, &missing_parent_bundle, std::slice::from_ref(&base))
            .await
            .expect_err("range 非空且输出路径不可写时必须返回 Err，不能误判为 NothingToBundle");
        let message = format!("{err:#}");
        assert!(
            message.contains("git bundle create 失败"),
            "应保留 git bundle create 的原始失败上下文，实际: {message}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_check_command_sets_git_no_lazy_fetch() {
        let dir = Path::new("/nonexistent-repo-for-env-check");
        let cmd = batch_check_command(dir);
        assert!(
            cmd.as_std()
                .get_envs()
                .any(|(k, v)| k == std::ffi::OsStr::new("GIT_NO_LAZY_FETCH") && v == Some(std::ffi::OsStr::new("1"))),
            "batch_check_command 必须显式设置 GIT_NO_LAZY_FETCH=1"
        );
    }

    #[test]
    fn rev_list_empty_check_command_sets_git_no_lazy_fetch() {
        let dir = Path::new("/nonexistent-repo-for-env-check");
        let tips = vec!["1111111111111111111111111111111111111111".to_string()];
        let cmd = rev_list_empty_check_command(dir, &tips);
        assert!(
            cmd.as_std()
                .get_envs()
                .any(|(k, v)| k == std::ffi::OsStr::new("GIT_NO_LAZY_FETCH") && v == Some(std::ffi::OsStr::new("1"))),
            "rev_list_empty_check_command 必须显式设置 GIT_NO_LAZY_FETCH=1"
        );
    }

    #[tokio::test]
    async fn known_locally_does_not_lazy_fetch_missing_tips_in_partial_clone() {
        let origin = temp_dir("partial-origin");
        git(&origin, &["init", "-q", "--bare"]);
        git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        git(&origin, &["config", "uploadpack.allowAnySHA1InWant", "true"]);

        let origin_url = format!("file://{}", origin.display());
        let seed = temp_dir("partial-seed");
        let _ = std::fs::remove_dir_all(&seed);
        let seed_clone = StdCommand::new("git").args(["clone", "-q", &origin_url, seed.to_str().unwrap()]).status().unwrap();
        assert!(seed_clone.success(), "seed clone 应该成功");

        let c1 = commit(&seed, "a.txt", "c1");
        git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);

        git(&seed, &["checkout", "-q", "-b", "other", &c1]);
        let other_commit = commit(&seed, "other.txt", "other");
        git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/other"]);

        let partial = temp_dir("partial-client");
        let _ = std::fs::remove_dir_all(&partial);
        let partial_clone = StdCommand::new("git")
            .args([
                "clone",
                "-q",
                "--filter=blob:none",
                "--branch",
                "main",
                "--single-branch",
                &origin_url,
                partial.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(partial_clone.success(), "partial clone 应该成功");

        let promisor = git(&partial, &["config", "--get", "remote.origin.promisor"]);
        assert_eq!(promisor, "true", "前置条件：必须造出真实的 partial clone (remote.origin.promisor=true)");

        let count_packs = |repo: &Path| -> usize {
            std::fs::read_dir(repo.join(".git/objects/pack"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("pack"))
                .count()
        };
        let packs_before = count_packs(&partial);

        let mut remote_tips = HashMap::new();
        remote_tips.insert("refs/heads/main".to_string(), c1.clone());
        remote_tips.insert("refs/heads/other".to_string(), other_commit.clone());
        remote_tips.insert("refs/heads/bogus".to_string(), "1111111111111111111111111111111111111111".to_string());

        let result = known_locally(&partial, &remote_tips).await.expect("partial clone 下 known_locally 不应失败或超时");
        assert_eq!(result, vec![c1], "origin 上存在但本地未 fetch 的 other_commit 不得触发 lazy-fetch 并被判成本地已知");

        let packs_after = count_packs(&partial);
        assert_eq!(packs_after, packs_before, "known_locally 不应向 .git/objects/pack 新增任何 pack 文件");

        let other_exists_locally = StdCommand::new("git")
            .arg("-C")
            .arg(&partial)
            .args(["cat-file", "-e", &other_commit])
            .env("GIT_NO_LAZY_FETCH", "1")
            .status()
            .unwrap();
        assert!(!other_exists_locally.success(), "other_commit 不应该被 lazy-fetch 写入本地对象库");

        let _ = std::fs::remove_dir_all(&origin);
        let _ = std::fs::remove_dir_all(&seed);
        let _ = std::fs::remove_dir_all(&partial);
    }
}
