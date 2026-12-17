//! runner 自身日志文件的**单一 owner**：按大小轮转 + 启动时接管 stdout/stderr。
//!
//! ## 这个模块解决什么
//!
//! 2026-09-30 生产只读核查：runner-mac-1 的 launchd `com.forge.host-runner` 把
//! `StandardOutPath`/`StandardErrorPath` 都指向 `/Users/builder/forge/runner.log`（普通文件、
//! 已 3.14GB），runner-mac-2 的 `com.forge.native-runner` 经机器侧 `start-daemon.sh` 最终也把
//! stdout/stderr 重定向到 `~/forge/runner.log`（870MB）。**launchd 的 `StandardOutPath` 只有
//! "打开 fd 交给子进程"这一件事，没有任何轮转能力**——文件只涨不落。
//!
//! ## 不变式（改这个模块前先读，它们解释了下面每一处设计）
//!
//! - **I1 单一 owner**：同一份落盘文件只能有一个 writer。进程内部轮转时，外部重定向不得
//!   再持有该路径的 fd。
//! - **I2 有界**：单文件 + 备份份数都有上限，任何写入速率下都不能无限增长。
//! - **I3 不丢诊断**：轮转 ≠ 丢弃。旧内容仍可查；**接管前就已经超限的那份老文件不做回收**
//!   （见 [`LogRotation::open`] 的归档分支）。
//! - **I4 不可写就响亮失败**：不静默丢弃、也不静默退化成"外部无上限文件"。
//! - **I5 可见性不降**：`tracing`、`println!`/`eprintln!`、panic、以及 tracing 装起来之前
//!   的早期失败输出，必须都还在同一个地方看得见。
//!
//! ## 关键机制：为什么必须 `dup2`，而不是"让 tracing 写自己的 writer"
//!
//! launchd / `start.sh` / 机器侧 `start-daemon.sh` 的重定向 fd **就是子进程自己的 fd1/fd2**
//! ——启动者不会留一份自己的 writer fd。于是：
//!
//! * **接管**（[`LogRotation::take_over_stdio`]）把受管文件 `dup2` 到 fd1/fd2 的那一刻，
//!   原来那个 inode 就**失去了唯一的 writer**，立刻停止增长。⇒ 这是"不用改任何生产机器上的
//!   plist / 脚本就能让 3.14GB 那个文件不再涨"的原因。
//! * **只做内部 rename 轮转、不重新 `dup2`，轮转是完全失效的**：fd1 仍指向被改名成 `.1` 的
//!   旧 inode，新写入继续落进那份备份里，新的同名文件永远是空的。⇒ [`LogRotation::rotate`]
//!   在 `stdio_owned` 时**每次都重新 `dup2`**，这条不是优化，是正确性前提。
//! * 因为所有输出都经过 fd1/fd2，`tracing` 层**不需要任何改动**（默认 writer 就是
//!   `std::io::stdout()`），`println!`/panic 也自动被同一个 owner 覆盖——这就是 I5 的落法。
//!
//! ## 与 Docker 那条路的关系
//!
//! **Docker runner 不走这条路**（本模块只在配置显式要求时生效，见下面的接线说明）。那条路上
//! 日志 owner 本来就是 dockerd（`docker run --log-opt max-size=50m --log-opt max-file=3`，见
//! `.claude/skills/forge-deploy` 目标 B），读者是 `docker logs`；接管 stdio 会让
//! `docker logs` 变哑，而 job 日志的 `println!` 镜像（`exec/logs.rs`）正是给它用的。
//!
//! ## 接线状态（2026-09-30）
//!
//! 已接线：`main.rs` 在**读配置之后、装配 tracing 之前**调用 [`take_over_own_log`]。是否接管
//! 完全由 `runner.toml` 的 `[logs].file` 决定（见 `config::LogsConfig` 的文档：为什么不自动
//! 检测环境）。不写这一段的机器——包括全部 Docker runner——行为与今天逐字节一致。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;

use crate::config::LogsConfig;

/// 单份日志文件的默认上限。**依据是字节速率，不是行速率**——这一点踩过坑，见下。
///
/// ## 为什么不能用"行速率"推
///
/// 第一版这里写的是「日志行约 120B ⇒ 64MiB ≈ 55 万行；runner-mac-2 的 relay WARN 实测
/// `144672 次 / ~20 天` ⇒ 单份可覆盖约两个月」。**那个推理错了**（2026-09-30 reviewer 指出）：
/// `144672` 是 `docs/todo/2026-09-09` 里**一类** WARN（`No route to host`）的命中数，折成字节约
/// 17MB；而 runner-mac-2 那份文件实测是 **870MB** ⇒ 那一类只占约 **2%**。用子类的行速率去推整份
/// 文件的寿命，结果高估一个数量级。这类错最坏的地方不是数字不准，而是**下一个人会照它做容量
/// 判断**（"我有两个月历史"），而它和本次要修的"日志里查不到东西"是同一类误判。
///
/// ## 现在的依据（字节，且把假设标出来）
///
/// 两台机器只读到两个**快照**（2026-09-29 只读核查）：runner-mac-1 `3.14GB`、runner-mac-2 `870MB`。
/// 文件各自的存活时长没有实测到，所以下面的日均值是**从"这两台已经跑了几个月"这个假设**推的，
/// **不是实测**——按 ≈20GB/年 量级估，约 `20–100 MB/天`：
///
/// | 上限 | 按 20MB/天 | 按 100MB/天 |
/// |---|---|---|
/// | 128MiB 单份 | ≈ 6.7 天 | ≈ 1.3 天 |
/// | 128MiB × 6 份（含当前） | ≈ 40 天 | ≈ 8 天 |
///
/// 取 128MiB 的判据是**够不够排障**，不是"能不能省磁盘"：构建失败的排查窗口是"几天内"，
/// 而 64MiB × 5 在快的那个速率下只剩不到一周的历史。上限本身仍然是有界的（合计 ≈ 768MiB/台），
/// 相对今天 3.14GB 的无上限是收敛的。
///
/// ✅ **这个默认值已经 team-lead 于 2026-10-01 确认采纳**（此前标注为"待裁定的建议值"）。
/// 要改它是有正当理由的：磁盘紧的机器（runner-pool-3 就是因为磁盘被 disable 过）可以调小，
/// 要更长历史就调大——两者都只是 runner.toml 里一行配置，不必改代码。
pub const DEFAULT_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// 默认保留的备份份数（`<path>.1` … `<path>.N`）。合计上限 ≈ 6 × 128MiB = 768MiB/台
/// （含当前那份；归档的老文件不在这个额度里，见 [`LogRotation::open`]）。
pub const DEFAULT_BACKUPS: usize = 5;

/// 忽略底层 I/O 错误（如满盘 `ENOSPC`、管道断开 `EPIPE`）的 `Write` 包装器。
///
/// 用于包裹 `tracing_subscriber::fmt` 的输出流：当 `runner.log` 所在磁盘写满时，
/// 保证任何 `tracing::warn!` / `tracing::error!`（尤其是 panic unwind 期间由 `Drop`
/// 触发的日志）都不会返回 `Err(ENOSPC)` 或触发内部 `eprintln!` 二次 panic 导致 SIGABRT。
pub struct IgnoreIoErrorWriter<W> {
    inner: W,
}

impl<W> IgnoreIoErrorWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<W: Write> Write for IgnoreIoErrorWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.inner.write(buf) {
            Ok(0) if !buf.is_empty() => Ok(buf.len()),
            Ok(n) => Ok(n),
            Err(_) => Ok(buf.len()),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        let _ = self.inner.write_all(buf);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.inner.flush();
        Ok(())
    }
}

/// 为 `tracing_subscriber::fmt::MakeWriter` 包装任意底层 `MakeWriter`，使每次产出的 writer
/// 均安全吞掉底层 I/O 错误。生产入口通过 [`IgnoreIoErrorMakeWriter::stdout`] 配合
/// `.log_internal_errors(false)` 提供双保险。
#[derive(Clone, Copy, Debug)]
pub struct IgnoreIoErrorMakeWriter<M = fn() -> std::io::Stdout> {
    inner: M,
}

impl IgnoreIoErrorMakeWriter<fn() -> std::io::Stdout> {
    pub fn stdout() -> Self {
        Self { inner: std::io::stdout }
    }
}

impl<M> IgnoreIoErrorMakeWriter<M> {
    #[cfg(test)]
    pub fn new(inner: M) -> Self {
        Self { inner }
    }
}

impl<'a, M> tracing_subscriber::fmt::MakeWriter<'a> for IgnoreIoErrorMakeWriter<M>
where
    M: tracing_subscriber::fmt::MakeWriter<'a>,
{
    type Writer = IgnoreIoErrorWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        IgnoreIoErrorWriter::new(self.inner.make_writer())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        IgnoreIoErrorWriter::new(self.inner.make_writer_for(meta))
    }
}

/// 轮转文件的权限位。日志可能含敏感字段（token 片段、路径、构建参数），**只给属主读写**。
/// 与 runner 同用户运行的读者（`tail`、macOS 的 ForgeRunnerAdmin App）不受影响。
const LOG_FILE_MODE: u32 = 0o600;

/// `open()` 期间发生的、**只能在装配 `tracing` 之后才说得出口**的事实。
///
/// 为什么要有这个结构体：`open()` 跑在 `tracing_subscriber::init()` **之前**（接管必须早于
/// 它，见文件头 I5），那一刻 `tracing::warn!` 没有任何订阅者、会被直接丢掉——一个"归档了
/// 3GB 老日志"这样重要的事件**如果只写在那里，就是一次静默**。所以 `open()` 只记录、不打印，
/// 由调用方在装配之后响亮地说一次。
#[derive(Debug, Default, Clone)]
pub struct OpenNotes {
    /// 被归档的老文件（路径 + 它原来的字节数），`None` = 没有需要归档的。
    pub archived: Option<(PathBuf, u64)>,
    /// 归档文件权限收紧失败的原因。
    ///
    /// 刻意**不因为它失败就不启动**：归档是 `rename`（只需目录写权限），而 `chmod` 需要
    /// 文件属主——一个由别的用户写下的老日志完全可能 rename 成功、chmod 失败。为这个把一台
    /// 构建机拦在启动之外，代价与收益不成比例；但也不能装作没发生，所以把原因带出来。
    pub archive_chmod_error: Option<String>,
}

/// 受管日志文件：唯一 owner。生命周期 = 「当前文件 + 编号备份链 + 归档的老文件」。
#[derive(Debug)]
pub struct LogRotation {
    path: PathBuf,
    max_bytes: u64,
    backups: usize,
    /// 当前正在写的文件。持有它同时也让 fd1/fd2（若已接管）有一个稳定的 `dup2` 源。
    file: File,
    /// fd1/fd2 是否已经被本实例接管——决定 `rotate()` 要不要重新 `dup2`。
    ///
    /// **不接管时绝不能 `dup2`**：单测进程也会构造本类型，无条件改 fd1 会把 `cargo test`
    /// 自己的输出劫持进日志文件（而且测试是并行线程，影响面不可控）。
    stdio_owned: bool,
    /// 见 [`OpenNotes`]：`open()` 自己说不出口、要交给调用方说的话。
    notes: OpenNotes,
}

impl LogRotation {
    /// 打开（必要时先把**已经超限**的现有文件归档掉）。
    ///
    /// 三种情形，各自的理由：
    /// 1. **文件不存在** ⇒ 新建。权限 [`LOG_FILE_MODE`]。
    /// 2. **存在且未超限** ⇒ 以 append 续写（**重启续写**：runner 重启不该把上一次的日志切断）。
    /// 3. **存在且已超限** ⇒ 先把它**归档**成 `<path>.<YYYYmmdd-HHMMSS>`，再新建空文件。
    ///    🔴 归档名**不在编号链里**，因此**永远不会被轮转回收**——这正是"不删旧日志"那条要求
    ///    的落点：runner-mac-1 那 3.14GB / runner-mac-2 那 870MB 会原样留下、只是不再增长。
    ///    如果改成"直接进编号链"，它们会在 `backups` 轮之后被当作最老的一份删掉。
    ///
    /// ⚠️ **归档文件仍然占磁盘，且永不自动清理**——这是 I3 的代价，不是遗漏。清理是人工决定
    ///    （一条 `rm` 掉 `<path>.<时间戳>` 的命令），运维文案里要说清，别让"不删"被读成"不用管"。
    pub fn open(path: impl Into<PathBuf>, max_bytes: u64, backups: usize) -> Result<Self> {
        let path = path.into();
        // **必须是绝对路径，不接受相对路径**：相对路径相对于 CWD，而 CWD 随启动方式而变
        // （launchd 下是 plist 的 `WorkingDirectory`、`start.sh` 下是 `$FORGE_HOME`、手工跑时
        // 又是另一个）。同一个 runner.toml 在三种启动方式下会把日志写到三个不同位置，而**三者
        // 都不报错**。这与本函数下面"不自动建目录"是同一条纪律：配置写错时，宁可拒绝启动，
        // 也不要落到一个"看起来正常的新位置"。
        if !path.is_absolute() {
            bail!(
                "日志路径必须是绝对路径（实际 {path:?}）：相对路径会随启动方式（launchd 的 \
                 WorkingDirectory / start.sh 的 cwd）落到不同位置，而三种情况都不报错"
            );
        }
        // `backups = 0` 不是"合理的最小值"而是"静默丢弃日志"——轮转时无处可放，只能删掉。
        // 与其在 `rotate()` 里悄悄退化成删除，不如在这里拒绝。
        if backups == 0 {
            bail!("日志备份份数必须 ≥ 1（0 会让轮转退化成『删掉旧日志』）：{path:?}");
        }
        if max_bytes == 0 {
            bail!("日志单文件上限必须 > 0：{path:?}");
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && !parent.exists()
        {
            bail!(
                "日志目录不存在：{}（runner 不自动建目录——目录是部署物，路径写错时\
                 『帮你建一个』会把错误变成一个看起来正常的新位置）",
                parent.display()
            );
        }

        // 情形 3：已经超限的老文件先归档。
        let mut notes = OpenNotes::default();
        match fs::metadata(&path) {
            Ok(meta) if meta.len() >= max_bytes => {
                let archive = unique_archive_path(&path);
                fs::rename(&path, &archive).with_context(|| {
                    format!("归档超限的日志文件失败：{} → {}", path.display(), archive.display())
                })?;
                // 顺手把归档的权限也收紧（它跟当前文件装的是同一类内容）。失败**不致命**，
                // 但要记下来（见 `OpenNotes::archive_chmod_error` 的完整理由）。
                notes.archive_chmod_error = fs::set_permissions(&archive, fs::Permissions::from_mode(LOG_FILE_MODE))
                    .err()
                    .map(|e| format!("{}（{e}）", archive.display()));
                notes.archived = Some((archive, meta.len()));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("读取日志文件大小失败：{}", path.display()));
            }
        }

        let file = open_private_append(&path)?;
        Ok(Self {
            path,
            max_bytes,
            backups,
            file,
            stdio_owned: false,
            notes,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 见 [`OpenNotes`]：调用方负责在 `tracing` 装配之后把这些事实说出来。
    pub fn notes(&self) -> &OpenNotes {
        &self.notes
    }

    /// 当前文件大小（`fstat`，不是按路径 `stat`——轮转后路径指向的可能是另一个 inode）。
    pub fn size(&self) -> Result<u64> {
        Ok(self
            .file
            .metadata()
            .with_context(|| format!("读取日志文件大小失败：{}", self.path.display()))?
            .len())
    }

    /// 写一段字节——**只有单测用**。
    ///
    /// 生产路径上任何写入都经 fd1/fd2（`println!`/`tracing`/panic 都走那里），本类型不暴露
    /// 写入口；所以这里 `#[cfg(test)]` 而不是留一个"生产代码里没有调用方的 pub API"
    /// （那种东西要么立刻变成死代码警告，要么被人加个 `allow` 盖住——两种都是本仓库的缺陷形态）。
    #[cfg(test)]
    pub fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.file
            .write_all(buf)
            .with_context(|| format!("写日志文件失败：{}", self.path.display()))
    }

    /// 把本受管文件接管到 fd1/fd2——**必须在 `tracing_subscriber` 初始化之前**调用，
    /// 这样早期失败（配置解析失败、panic）也落进同一个文件（I5）。
    ///
    /// 调用成功后 `stdio_owned = true`，此后 [`rotate`](Self::rotate) 会跟着重新 `dup2`。
    pub fn take_over_stdio(&mut self) -> Result<()> {
        let fd = self.file.as_raw_fd();
        for target in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            // dup2 对文件描述符表是原子的；两个 fd 与 `self.file` 共享同一个 file description
            // ⇒ 一起继承 O_APPEND，并发写不会互相覆盖（见 `concurrent_writes_do_not_interleave`）。
            let rc = unsafe { libc::dup2(fd, target) };
            if rc < 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("把日志文件接管到 fd {target} 失败：{}", self.path.display()));
            }
        }
        self.stdio_owned = true;
        Ok(())
    }

    /// 超过上限就轮转。返回是否真的转了（后台守卫任务靠它做节流/日志）。
    ///
    /// 每次进来**先自愈**（[`repin_current_file`](Self::repin_current_file)）。这不是可选的
    /// 兜底：`self.file` 的 inode 一旦与 `self.path` 上的 inode 对不上（上一次轮转半途失败 /
    /// 外部动了这个路径 / fd1 的 `dup2` 曾经失败），必须先对齐再决定下一步——否则后面推进编号链
    /// 的动作会作用在一个不一致的状态上，见 `repin_current_file` 的文档。
    pub fn maybe_rotate(&mut self) -> Result<bool> {
        self.repin_current_file()?;
        let size = self.size()?;
        if size < self.max_bytes {
            return Ok(false);
        }
        self.rotate()?;
        Ok(true)
    }

    /// 把「`self.file` 的 inode = `self.path` 上的 inode = fd1 指向的 inode」这三者重新对齐。
    /// 返回是否做过修改。
    ///
    /// 🔴 **为什么必须存在**（2026-09-30 reviewer blocker）：`rotate()` 会 rename 走 `path`、
    /// 再建一份新的。**如果"建新文件"那一步失败**（ENOSPC / EACCES / EMFILE），磁盘上就已经
    /// 没有 `path` 了，而 `self.file` / fd1 还指着那份被改名成 `.1` 的 inode。此时若盲目重试
    /// `rotate()`，第 4 步的 `(1..backups).rev()` 会把 **`.1`（= 正在写的活文件）** 往 `.2`
    /// 挪一格；每重试一拍挪一格，`backups` 拍之后第 3 步的 `remove_file` 就**把活日志删掉**，
    /// 而 fd1 继续写一个已 unlink 的 inode——日志在文件系统上彻底消失、还占着磁盘，且**连报错
    /// 本身都写进那个看不见的 inode**。所以：**在任何推进编号链的动作之前，先确认当前文件在位。**
    ///
    /// 三种被修复的状态，以及各自的处理：
    /// * `path` 不存在（上一次轮转在"暂存就位"那步失败）⇒ 按当前路径重新建一份；
    ///   **不动编号链**——那种状态下的 `.1` 很可能就是我们在写的那份。
    /// * `path` 存在但不是我们在写的 inode（外部手工轮转 / 有人换了文件）⇒ 采用路径上那一份，
    ///   并告警（不是我们造成的，但必须让人知道"你换的那个文件现在归 runner 写了"）。
    /// * 前两者都成立、但 fd1/fd2 **有任一个**不是当前文件（上一次 `dup2` 失败）⇒ 只重新 `dup2`。
    fn repin_current_file(&mut self) -> Result<bool> {
        let file_ino = inode_of_fd(self.file.as_raw_fd());
        let path_ino = inode_of_path(&self.path);
        let current_ok = file_ino.is_some() && file_ino == path_ino;
        // 没接管过 stdio 时（单测进程）这一项恒为"OK"，绝不能去 dup2——那会把 cargo test
        // 自己的输出劫持进日志文件。
        //
        // 🔴 **fd1 和 fd2 都要核**：`take_over_stdio` 里是两个独立的 `dup2`，第二个失败
        // （比如 `dup2` 被信号打断返回 EINTR）会留下"fd1 已对齐、fd2 还指着旧 inode"的状态。
        // 只看 fd1 的话，这种状态会被判成"已对齐"而在下面提前 `return Ok(false)`，落后的 fd2
        // **永远不再修正**——stderr 会一直写进被改名成 `.1` 的那一份，绕过单文件上限无界增长，
        // 也就是本模块要消灭的那个形态，只不过换到了 stderr 这一路。
        let stdio_ok = !self.stdio_owned
            || (file_ino.is_some()
                && inode_of_fd(libc::STDOUT_FILENO) == file_ino
                && inode_of_fd(libc::STDERR_FILENO) == file_ino);

        if current_ok && stdio_ok {
            return Ok(false);
        }

        if !current_ok {
            // 半成品状态：顺手清掉上次失败留下的暂存文件（best-effort，清理本身不是目的）。
            let _ = fs::remove_file(staged_path(&self.path));
            let existed = path_ino.is_some();
            self.file = open_private_append(&self.path)?;
            // 两种情况严重性不同，级别也不同：路径不见了 = **我们**上一次轮转没做完；
            // 路径上有别的文件 = 有人从外部动了它。两种都必须响。
            if existed {
                tracing::warn!(
                    path = %self.path.display(),
                    path_inode = path_ino.unwrap_or_default(),
                    previous_inode = file_ino.unwrap_or_default(),
                    "日志当前文件已被外部替换，runner 改为接管路径上这一份；编号链未被推进"
                );
            } else {
                tracing::error!(
                    path = %self.path.display(),
                    previous_inode = file_ino.unwrap_or_default(),
                    "日志当前文件缺失（上一次轮转未能完成），已重新建一份并继续；编号链未被推进"
                );
            }
        }

        if self.stdio_owned {
            self.take_over_stdio()?;
        }
        Ok(true)
    }

    /// 轮转：把新文件建在暂存名（`.tmp`）上——**失败即原样返回、磁盘一格未动** → 回收最老
    /// 一份 → `path.N-1 → path.N` 逐级滚动 → `path → path.1` → 暂存名就位成 `path` →
    /// 若已接管 stdio 则重新 `dup2`。
    ///
    /// 🔴 **顺序不能调换**（2026-09-30 reviewer blocker）：这几步里唯一的**破坏性**动作是
    /// "把 `path` 改名走"（它一旦发生，当前文件就不在位了），而唯一会**因外部原因失败**的动作
    /// 是"建新文件"（ENOSPC / EACCES / EMFILE）。所以必须**先建后搬**：建不出来就原样返回、
    /// 编号链一格没动；反过来"先搬后建"会让建文件失败必然落在一个**已经没有当前文件**的状态上，
    /// 活日志被后续重试一步步推向链尾删掉。各步的推演见第 1 步的注释与
    /// [`Self::repin_current_file`]。
    ///
    /// （早期实现是"先 rename 再新建"，当时的注释写着"必须先 rename 再新建，否则新建会把
    /// rename 的源覆盖掉"——那是在**新建与源同名**的前提下才成立的说法。现在新建落在不同名的
    /// `runner.log.tmp` 上，那个顾虑不存在。）
    pub fn rotate(&mut self) -> Result<()> {
        // 0. 半成品状态不推进编号链（见 repin_current_file 的完整推演）。
        self.repin_current_file()?;

        // 1. 🔴 **先把新文件建出来**（暂存名），失败即返回——此时磁盘上**什么都没动**。
        //
        //    为什么必须排在最前：建文件是这几步里**唯一会因为外部原因失败**的动作
        //    （ENOSPC / EACCES / EMFILE），而搬编号链是破坏性的（`path` 被改名走、最老一份被删）。
        //    把破坏性的排在前面、可能失败的垫后，就等于让"建文件失败"这个最常见的故障必然落在
        //    一个**已经没有当前文件**的状态上——活日志会被后续重试一步步推到链尾删掉
        //    （完整推演见 `repin_current_file`）。反过来先建暂存：建不出来就原样返回，编号链
        //    一格没动；而暂存建好之后剩下的三步只依赖**同目录 rename**，那是本模块能给出的
        //    最强原子性（同目录 rename 不会因为磁盘满而失败）。
        let staged = staged_path(&self.path);
        // 清掉上一次失败可能留下的暂存文件：best-effort（不存在时返回 NotFound，正是我们要的）。
        let _ = fs::remove_file(&staged);
        let new_file = open_private_append(&staged)?;

        // 2. 轮转前把 fd1/fd2 的缓冲刷出去，让"轮转前那一瞬"的内容完整落在**这一份**里，
        //    而不是在 dup2 之后被写进新文件（会让日志看起来像丢了一段）。
        if self.stdio_owned {
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
        }

        // 3. 丢掉最老的一份。这里是整个模块唯一会**删除**日志的地方，且只删编号链里超出
        //    `backups` 的那一份；归档的老文件（`<path>.<时间戳>`）不在这个链里，删不到。
        let oldest = self.backup_path(self.backups);
        match fs::remove_file(&oldest) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("回收最老的日志备份失败：{}", oldest.display()));
            }
        }

        // 4. `.N-1 → .N` 逐级滚动（从大到小，避免互相覆盖）。
        for i in (1..self.backups).rev() {
            let from = self.backup_path(i);
            if from.exists() {
                let to = self.backup_path(i + 1);
                fs::rename(&from, &to)
                    .with_context(|| format!("滚动日志备份失败：{} → {}", from.display(), to.display()))?;
            }
        }

        // 5. 当前文件 → `.1`。
        let to = self.backup_path(1);
        fs::rename(&self.path, &to)
            .with_context(|| format!("轮转当前日志失败：{} → {}", self.path.display(), to.display()))?;

        // 6. 暂存文件就位。
        fs::rename(&staged, &self.path)
            .with_context(|| format!("把新日志就位失败：{} → {}", staged.display(), self.path.display()))?;

        // 7. 🔴 让 fd1/fd2 跟上——**这一步是正确性前提，不是优化**（见文件头）。
        //    失败必须响亮：静默跳过的话 fd1 会继续写被改名成 `.1` 的旧 inode，
        //    表现是"新的 runner.log 永远是空的、日志全跑进备份里"，而它看起来像"没在写日志"。
        //    即使这一步失败，下一次 `maybe_rotate` 的 `repin_current_file` 也会把它修回来
        //    （那种状态下 `self.file` 已经是新的当前文件，只有 fd1 还落后）。
        self.file = new_file;
        if self.stdio_owned {
            self.take_over_stdio()?;
        }
        Ok(())
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        let mut name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        name.push_str(&format!(".{index}"));
        self.path.with_file_name(name)
    }
}

/// 后台按拍检查并轮转，`shutdown` 被 cancel 时退出。
///
/// **它拥有 `log`**：生产路径上所有写入都经 fd1/fd2（`dup2` 出来的），所以除了这个守卫
/// 没有人需要 `&mut LogRotation`。让守卫独占所有权，比共享 `Arc<Mutex<..>>` 少一类锁竞争，
/// 也少一个"别处持有旧 file 句柄、轮转后继续往备份里写"的漏洞。
///
/// 一秒一拍而不是挂在写路径上：写路径是 fd1，进程拿不到"刚写了一条"的回调；`fstat` 一次
/// 是常数开销，超限最多晚一个间隔被发现——按**字节速率**（依据见 `DEFAULT_MAX_BYTES` 的文档），
/// 一秒里多写的量相对 128MiB 的量级可忽略。
pub async fn rotation_guard(mut log: LogRotation, interval: Duration, shutdown: CancellationToken) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = ticker.tick() => {
                match log.maybe_rotate() {
                    Ok(true) => tracing::info!(path = %log.path().display(), "日志超过单文件上限，已轮转"),
                    Ok(false) => {}
                    // 轮转失败不退出循环：下一次 tick 会再试。但必须响亮——静默失败等于
                    // 文件继续无限增长（正是本模块要消灭的那个形态）。
                    Err(err) => tracing::error!(error = %err, path = %log.path().display(), "日志轮转失败，下个周期重试"),
                }
            }
        }
    }
}

/// 轮转守卫的句柄。**活得越久越好**——`main()` 用 `let _log = ...;` 绑住它，进程退出时 drop。
///
/// drop 时 cancel 掉守卫的 token（守卫下一拍就退出）。今天不 cancel 也"没事"（进程退出会带走
/// 所有任务、而写入是行缓冲的、没有需要 flush 的滞留状态），但让所有权显式化，免得日后有人
/// 往守卫里加了"退出前必须落盘"的东西而没人发现它从来没被收尾过。
pub struct LogHandle {
    path: PathBuf,
    /// 接管过程中攒下的、要等 tracing 装好才说得出口的事实（见 [`OpenNotes`]）。
    notes: OpenNotes,
    shutdown: CancellationToken,
    // 持有 JoinHandle 而不是让它悬空：语义上"这个任务归这个句柄管"。
    // （技术上 drop 一个 JoinHandle 只是 detach，不会取消任务；这里不靠它做取消，靠上面的 token。）
    _guard: tokio::task::JoinHandle<()>,
}

impl LogHandle {
    /// 受管日志文件路径（接线后可观测/上报用）。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 见 [`OpenNotes`]。
    pub fn notes(&self) -> &OpenNotes {
        &self.notes
    }
}

impl Drop for LogHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// 轮转检查的周期。超限最多晚一个周期被发现，多写的量 = 速率 × 周期。
const ROTATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// 按配置决定要不要让 runner 自己接管日志。**在装配 `tracing_subscriber` 之前调用**
/// （见文件头 I5：这样配置解析之后的一切——包括随后 tracing 装起来时的失败——都在同一个
/// 文件里）。
///
/// * 没配 `[logs].file` ⇒ 返回 `Ok(None)`，**什么都不做**（Docker runner 走的就是这条；
///   它的 owner 是 dockerd）。
/// * 配了 ⇒ 打开/归档 → `dup2` 接管 fd1/fd2 → `tokio::spawn` 轮转守卫，返回句柄。
///
/// ⚠️ **本函数必须在 tokio 运行时上下文里调用**（内部 `tokio::spawn`）。`main()` 是
/// `#[tokio::main]`，函数体本身就在运行时里，所以这是天然满足的。
///
/// 【失败即拒绝启动，不降级】打不开日志文件时返回 `Err`，由 `main()` 带出去、进程非零退出。
/// 理由：唯一"不退出"的替代方案是**继续写外部重定向的那份无上限文件**——那正是这次要修的
/// 缺陷本身（3.14GB / 870MB），而且它会让这台机器**静默地**跑在无上限日志上几周。宁可响。
/// 代价要说清：磁盘满/权限错时这台 runner 起不来，需要人工介入（launchd 的 KeepAlive 会
/// 反复重启并把失败写进 plist 的 StandardErrorPath，是响的，不是静默的）。
pub fn take_over_own_log(cfg: &LogsConfig) -> Result<Option<LogHandle>> {
    let Some((path, max_bytes, backups)) = cfg.active_policy() else {
        return Ok(None);
    };

    // Docker 路径上配了这个开关就是配置错误，而不是"另一种用法"：容器里的 stdout/stderr 由
    // dockerd 的 `--log-opt` 拥有、`docker logs` 是它的读者，接管之后两条都会变哑。
    // 这里刻意**不去嗅探环境做静默降级**（那会变成一个"配了没生效、也不报错"的形态），
    // 而是按事实拒绝并说清该怎么做。
    reject_in_container(&path, Path::new(CONTAINER_MARKER).exists())?;

    let mut rotation = LogRotation::open(&path, max_bytes, backups)?;
    // 接管必须在这里、tracing 装配之前（见文件头 I5）。
    rotation.take_over_stdio()?;
    let notes = rotation.notes().clone();
    let shutdown = CancellationToken::new();
    let guard = tokio::spawn(rotation_guard(rotation, ROTATION_CHECK_INTERVAL, shutdown.clone()));
    Ok(Some(LogHandle {
        path,
        notes,
        shutdown,
        _guard: guard,
    }))
}

/// 「配了 `[logs]` 却在容器里」这条配置冲突的判据。
///
/// 抽成**纯函数**（容器标记是否存在由调用方传进来）有两个理由，都不是为了好看：
/// 1. 它让这条分支**可以被单测覆盖**——生产上 `/.dockerenv` 是硬编码常量、在非容器机器上
///    造不出来，写成内联 `if` 就等于这段判据永远零覆盖（一个只在生产才跑、且跑错方向才会
///    被发现的判断）。
/// 2. `container_marker_exists` 是**入参**而不是函数里的全局探测，所以测试不需要去造一个
///    `/.dockerenv`（那要 root、还会污染机器），也不会因为 CI 恰好跑在容器里而行为漂移。
fn reject_in_container(path: &Path, container_marker_exists: bool) -> Result<()> {
    if !container_marker_exists {
        return Ok(());
    }
    bail!(
        "runner.toml 配了 [logs].file = {}，但当前进程在容器里（见到 {CONTAINER_MARKER}）。\
         容器里 stdout/stderr 的 owner 是 dockerd——日志轮转用 \
         `docker run --log-opt max-size=50m --log-opt max-file=3` 配，读者是 `docker logs`；\
         由 runner 接管会让 `docker logs` 变哑（job 日志的 println! 镜像正是给它看的）。\
         请删掉 runner.toml 里的 [logs] 段。",
        path.display()
    )
}

/// 容器标记文件的路径。Docker 会在容器里创建它；这是**判据**而不是"能力探测"：
/// 它只用来在配置自相矛盾时拒绝启动（见 [`take_over_own_log`]），不会让任何正常的
/// 部署路径悄悄换一条道走。
const CONTAINER_MARKER: &str = "/.dockerenv";

/// 轮转时先把新文件建在这里，等编号链搬完之后再 `rename` 成就位的 `path`。
///
/// 用固定名（不带 pid）而不是 `<path>.<pid>.tmp`：固定名让**下一次启动**能顺手清掉上一次
/// 崩溃留下的暂存文件；而"同一个路径只有一个 runner 在写"是这条固定名成立的前提——它同时也是
/// 整个模块的前提（两个 writer 抢同一个日志文件本来就不成立）。
fn staged_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "runner.log".to_string());
    name.push_str(".tmp");
    path.with_file_name(name)
}

/// 某个 fd 当前指向的 inode 号。`None` = 问不到（问不到就当作"对不上"，交给自愈去修）。
///
/// 🔴 **走 std 的 [`MetadataExt::ino`]，不走 `libc::fstat` 的 `st_ino` 字段**：后者的类型
/// **随平台而变**（`libc` 里 `ino_t` 就有 `u64` / `u32` / `c_ushort` / `i64` 好几种定义），
/// 于是在"本来就是 64 位"的平台上，`st.st_ino as u64` 就是一次多余转换。
///
/// ⚠️ **但这跟"平台"没关系——它是工具链版本差异，实测过**：2026-10-01 在**同一台机器、同一份
/// 源码**上分别跑 clippy 1.91.1（CI 用的那条线）与 1.95.0（开发机 Homebrew 的），**前者报
/// `clippy::unnecessary_cast`、后者不报**。v0.24.6 的 CI 就是这么挂的——而同一时刻开发机
/// `cargo clippy` 是干净的。所以"本机 clippy 干净"**证明不了** CI 干净，反过来也一样；判断
/// 依据只能是"这个写法本身还留没留可被吹毛求疵的东西"。
///
/// `MetadataExt::ino()` 在所有 unix 上都返回 `u64`，这类"类型随平台/版本变"的问题在类型层面
/// 就不存在了；而且它和 [`inode_of_path`] 用的是同一个 API ⇒ 两个函数返回的 inode 属于同一口径，
/// 拿它们比较才有意义。
fn inode_of_fd(fd: RawFd) -> Option<u64> {
    // 借 fd 造一个 `File` 只为调 `metadata()`，**必须用 `ManuallyDrop` 包住**：`File` 的析构会
    // `close(fd)`，而这个 fd 属于调用方（`self.file` 的，或进程自己的 0/1/2），被这个临时值
    // 关掉就会当场毁掉我们正在检查的东西。
    //
    // SAFETY: `from_raw_fd` 本身不读 fd，只是把裸 fd 包起来，真正的系统调用在 `metadata()`
    // 里（内部就是 `fstat`）；fd 无效时它返回 `Err`，对应下面的 `None`。`ManuallyDrop` 保证
    // 这个临时 `File` 离开作用域时**不会** `close(fd)`。
    let borrowed = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    borrowed.metadata().ok().map(|m| m.ino())
}

/// 路径上的 inode 号。`None` = 路径不存在或 `stat` 失败。
fn inode_of_path(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.ino())
}

/// 以 append + [`LOG_FILE_MODE`] 打开（不存在则创建）。
///
/// ⚠️ `.mode()` **只在创建时生效**：文件已存在时它不会把权限收紧。所以这里对已存在的文件
/// 显式 `set_permissions`——否则一台历史上留下 0644 日志的机器会一直保持 0644，
/// 而"新机器是 0600、老机器还是 0644"这种差异不会有任何东西报出来。
fn open_private_append(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(LOG_FILE_MODE)
        .open(path)
        .with_context(|| format!("打开日志文件失败：{}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(LOG_FILE_MODE))
        .with_context(|| format!("收紧日志文件权限失败：{}", path.display()))?;
    Ok(file)
}

/// 给归档文件取一个不冲突的名字：`<path>.<YYYYmmdd-HHMMSS>`，同秒内重名则追加 `.N`。
///
/// 用本地时间（跟 runner 日志行首的时间戳同一套口径），且**刻意不用编号**——编号会被
/// `rotate()` 的回收逻辑当成自己人删掉，而归档的老日志必须永久留下（I3）。
fn unique_archive_path(path: &Path) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let base_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "runner.log".to_string());
    let first = path.with_file_name(format!("{base_name}.{stamp}"));
    if !first.exists() {
        return first;
    }
    for n in 1u32.. {
        let candidate = path.with_file_name(format!("{base_name}.{stamp}.{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("u32 范围内必然找到空位")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// 每个用例一个独立目录（同一进程内并行跑，不能共用路径）。
    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-logging-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    /// 编号备份链里的文件名（`.1`…`.N`），排序后返回。
    fn backup_names(dir: &Path, base: &str) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .expect("读目录")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.strip_prefix(&format!("{base}."))
                    .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
            })
            .collect();
        out.sort();
        out
    }

    /// 归档文件名（`.YYYYmmdd-HHMMSS`，可能带 `.N` 后缀）——**不是**数字后缀的那些。
    fn archive_names(dir: &Path, base: &str) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .expect("读目录")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.strip_prefix(&format!("{base}.")).is_some_and(|rest| {
                    let head = rest.split('.').next().unwrap_or("");
                    head.len() >= 15 && head.contains('-')
                })
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn open_creates_file_with_owner_only_permissions() {
        let dir = temp_dir("mode");
        let path = dir.join("runner.log");
        let _log = LogRotation::open(&path, 1024, 2).expect("打开应成功");

        let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, LOG_FILE_MODE, "日志可能含敏感字段，必须是 {LOG_FILE_MODE:o}，实际 {mode:o}");
    }

    /// 反证：文件已存在但权限是 0644 时会被收紧。撤销 `open_private_append` 里的
    /// `set_permissions` → 这条会读到 0644 而失败（`.mode()` 只在创建时生效，不改已有文件）。
    #[test]
    fn open_tightens_permissions_of_an_existing_loose_file() {
        let dir = temp_dir("mode-existing");
        let path = dir.join("runner.log");
        fs::write(&path, "old\n").expect("预置文件");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("预置权限");

        let _log = LogRotation::open(&path, 1024, 2).expect("打开应成功");

        let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, LOG_FILE_MODE, "已存在的宽松权限必须被收紧，实际 {mode:o}");
    }

    /// 重启续写：文件远未超限时，重新 `open` 必须**接着写**，不能截断（runner 重启不该
    /// 把上一次的日志切断）。撤销 `.append(true)` 改成 `.truncate(true)` → 旧内容消失、断言失败。
    #[test]
    fn open_appends_to_existing_file_under_the_limit() {
        let dir = temp_dir("append");
        let path = dir.join("runner.log");
        fs::write(&path, "上一次运行留下的\n").expect("预置文件");

        let mut log = LogRotation::open(&path, 4096, 2).expect("打开应成功");
        log.write_all("这一次运行追加的\n".as_bytes()).expect("写");

        let content = read(&path);
        assert!(content.contains("上一次运行留下的"), "旧内容必须保留（重启续写），实际: {content:?}");
        assert!(content.contains("这一次运行追加的"), "新内容必须追加在同一份文件里");
        assert_eq!(backup_names(&dir, "runner.log"), Vec::<String>::new(), "未超限时不该产生任何备份");
    }

    /// 接管前就已经超限的老文件：**归档、不删、不进编号链**（I3）。
    /// 撤销归档分支 → `runner.log` 会带着 3.14GB 的历史继续长（本模块要修的 bug 本身）。
    #[test]
    fn open_archives_an_oversized_existing_file_instead_of_deleting_it() {
        let dir = temp_dir("archive");
        let path = dir.join("runner.log");
        let huge = "x".repeat(2048);
        fs::write(&path, &huge).expect("预置超大文件");

        let log = LogRotation::open(&path, 1024, 3).expect("打开应成功");
        assert_eq!(log.size().expect("size"), 0, "归档后当前文件应当从 0 开始");

        let archives = archive_names(&dir, "runner.log");
        assert_eq!(archives.len(), 1, "应当恰好产生一份归档，实际: {archives:?}");
        let archived_path = dir.join(&archives[0]);
        assert_eq!(read(&archived_path), huge, "归档必须原样保留旧内容（不删旧日志）");
        assert_eq!(backup_names(&dir, "runner.log"), Vec::<String>::new(), "归档不能进编号链——进去就会被轮转回收掉");

        // `open()` 跑在 tracing 装配之前，所以它**不能**自己 `tracing::warn!`（会被丢掉）。
        // 归档这件事必须经 `notes()` 交出去——把这条钉住：撤销 `notes.archived = ...` 那行，
        // 本断言会失败，而生产上表现为"3GB 老日志被归档了、但没有任何人被告知"。
        let notes = log.notes().clone();
        assert_eq!(
            notes.archived.as_ref().map(|(p, n)| (p.clone(), *n)),
            Some((archived_path.clone(), 2048)),
            "归档事实必须经 OpenNotes 报出去（open() 里 tracing 还没有订阅者）"
        );
        assert_eq!(notes.archive_chmod_error, None, "本用例的归档文件属主是当前用户，收紧权限应当成功");

        // 归档文件的权限被收紧成 0600（跟当前文件同一类内容）。
        let mode = fs::metadata(&archived_path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, LOG_FILE_MODE, "归档文件也该收紧权限，实际 {mode:o}");

        // 归档名必须让 `rotate()` 的"只删编号链"逻辑够不着：直接轮转一轮，归档仍在。
        let mut log = log;
        log.rotate().expect("轮转");
        assert!(archived_path.exists(), "轮转一轮之后归档文件必须仍然存在");
    }

    #[test]
    fn maybe_rotate_does_nothing_below_the_limit() {
        let dir = temp_dir("below");
        let path = dir.join("runner.log");
        let mut log = LogRotation::open(&path, 4096, 2).expect("打开");
        log.write_all(b"short\n").expect("写");

        assert!(!log.maybe_rotate().expect("maybe_rotate"), "未超限不该轮转");
        assert_eq!(backup_names(&dir, "runner.log"), Vec::<String>::new());
        assert!(read(&path).contains("short"));
    }

    /// 跨阈值：写到超限之后 `maybe_rotate` 触发，当前文件重置、内容进入 `.1`。
    #[test]
    fn maybe_rotate_fires_when_the_current_file_crosses_the_limit() {
        let dir = temp_dir("cross");
        let path = dir.join("runner.log");
        let mut log = LogRotation::open(&path, 100, 3).expect("打开");

        log.write_all(&[b'a'; 60]).expect("写 60B");
        assert!(!log.maybe_rotate().expect("maybe_rotate"), "60 < 100 不该转");
        log.write_all(&[b'b'; 60]).expect("再写 60B");

        assert!(log.maybe_rotate().expect("maybe_rotate"), "120 >= 100 应当轮转");
        assert_eq!(log.size().expect("size"), 0, "轮转后当前文件从 0 开始");
        assert_eq!(read(&dir.join("runner.log.1")).len(), 120, "旧内容应完整进入 .1");
    }

    /// 多个备份回收：连续轮转 `backups + 2` 次，编号链里最多留 `backups` 份，
    /// 且留下的是**最新的**那几份（最老的被丢弃，不是最新被丢）。
    /// 撤销 `(1..backups).rev()` 那个边界 → 会多留一份或滚动方向错，断言失败。
    #[test]
    fn rotate_keeps_at_most_backups_and_drops_the_oldest() {
        let dir = temp_dir("recycle");
        let path = dir.join("runner.log");
        let backups = 2;
        // 每轮只写不到 10 字节，容量给足——这条测的是轮转链，不是阈值。
        let mut log = LogRotation::open(&path, 10_000, backups).expect("打开");

        // 第 i 轮写入第 i 代的内容，然后轮转，让每份备份可以按内容认出来。
        for generation in 0..(backups + 2) {
            log.write_all(format!("gen{generation}\n").as_bytes()).expect("写");
            log.rotate().expect("轮转");
        }

        let names = backup_names(&dir, "runner.log");
        assert_eq!(names.len(), backups, "编号链最多留 {backups} 份，实际 {names:?}");

        // 当前文件是空的（刚轮转过），.1 里是最后写的那一代。
        assert_eq!(log.size().expect("size"), 0);
        assert!(read(&dir.join("runner.log.1")).contains(&format!("gen{}", backups + 1)), "最新的一代应当留在 .1");

        // 最老的两代已经不存在于任何编号备份里。
        for gone in 0..2 {
            let needle = format!("gen{gone}\n");
            let still_there: Vec<String> = names
                .iter()
                .filter(|n| read(&dir.join(n)).contains(&needle))
                .cloned()
                .collect();
            assert!(
                still_there.is_empty(),
                "第 {gone} 代（最老）应当已被回收，但它还在 {still_there:?}"
            );
        }
    }

    /// 并发写：多线程各写自己的整行，O_APPEND 保证每行完整、不互相覆盖、总数不丢。
    /// 撤销 `append(true)`（改成普通写）→ 行会互相覆盖，总数对不上，断言失败。
    #[test]
    fn concurrent_writes_do_not_interleave_or_lose_lines() {
        const THREADS: usize = 8;
        const LINES_PER_THREAD: usize = 200;

        let dir = temp_dir("concurrent");
        let path = dir.join("runner.log");
        let log = LogRotation::open(&path, 16 * 1024 * 1024, 2).expect("打开");
        let file = Arc::new(log.file.try_clone().expect("dup 句柄"));

        std::thread::scope(|scope| {
            for t in 0..THREADS {
                let file = Arc::clone(&file);
                scope.spawn(move || {
                    for i in 0..LINES_PER_THREAD {
                        // 一行一次 write_all：O_APPEND 下这次写的偏移更新与数据是原子的。
                        let line = format!("t{t}-{i:04}\n");
                        let mut f = &*file;
                        f.write_all(line.as_bytes()).expect("写");
                    }
                });
            }
        });

        let content = read(&path);
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), THREADS * LINES_PER_THREAD, "不能丢行，也不能写出半行（撕裂）");
        for t in 0..THREADS {
            for i in 0..LINES_PER_THREAD {
                let needle = format!("t{t}-{i:04}");
                assert_eq!(
                    lines.iter().filter(|l| **l == needle).count(),
                    1,
                    "每一行都应当恰好出现一次：{needle}"
                );
            }
        }
    }

    /// 轮转（rename）与并发写交错时**不丢行、不重复、不撕裂**。
    ///
    /// 这条锁的是"轮转本身会不会吃掉正在写的内容"：写者持有的是最初那份 inode 的句柄，
    /// 它会被逐级改名成 `.1`…`.N`，所以每一行最终落在链上的某一个文件里——把
    /// 「当前文件 ∪ 全部备份」读出来，必须与"写者声称写完的那些行"**逐行相等**。
    ///
    /// ⚠️ 两个刻意的设计（都是踩过的坑，别改回去）：
    /// 1. **轮转次数由主线程受控调用 `rotate()`，不靠 `maybe_rotate()` 轮询阈值**。
    ///    早先的写法是 `while done < ROTATIONS { if maybe_rotate()? { done += 1 } }`——
    ///    写者一旦先写完，当前文件就再也不会越过阈值，`maybe_rotate()` 永远是 `false`，
    ///    这个循环**死等**（实测挂死超过 60 秒）。用阈值驱动"必须在测试里由写者持续
    ///    喂数据"才成立，而写者什么时候写完不受主线程控制 ⇒ 必然是个偶发挂死。
    /// 2. **`backups` 必须大于轮转次数**，否则最老的那份会被 `rotate()` 按设计回收掉，
    ///    写者最早的几行就"合理地"消失了，断言变成在考回收策略而不是考并发轮转
    ///    （回收策略由 `rotate_keeps_at_most_backups_and_drops_the_oldest` 单独覆盖）。
    #[test]
    fn all_lines_survive_a_concurrent_rotation() {
        const THREADS: usize = 4;
        const ROTATIONS: usize = 5;
        /// 每线程最多写这么多行——只为封住内存/断言规模，正常跑不到（下面会先等够 32 行）。
        const MAX_LINES_PER_THREAD: usize = 5_000;
        /// 开始轮转之前，每个写者至少要已经写出去这么多行——保证"轮转确实发生在写的过程中"，
        /// 而不是写者刚好都写完了才开始转（那样这条测试就退化成单线程轮转了）。
        const WARMUP_LINES_PER_THREAD: usize = 32;

        /// 这条测试**不用阈值驱动**（见下面第 1 点），给一个不可能触发的上限，
        /// 让"轮转次数"完全由主线程显式调用 `rotate()` 决定。
        const NO_THRESHOLD: u64 = u64::MAX;

        let dir = temp_dir("rotate-race");
        let path = dir.join("runner.log");
        let mut log = LogRotation::open(&path, NO_THRESHOLD, ROTATIONS + 2).expect("打开");
        let file = Arc::new(log.file.try_clone().expect("dup 句柄"));

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let written: Vec<Arc<AtomicUsize>> = (0..THREADS).map(|_| Arc::new(AtomicUsize::new(0))).collect();

        std::thread::scope(|scope| {
            for t in 0..THREADS {
                let file = Arc::clone(&file);
                let written = Arc::clone(&written[t]);
                let stop = Arc::clone(&stop);
                scope.spawn(move || {
                    for i in 0..MAX_LINES_PER_THREAD {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let line = format!("t{t}-{i:06}xxxxxxxxxxxxxxxxxxxxxx\n");
                        // 一行一次 `write()`（不是 `write_all`）：O_APPEND 下一次 `write()`
                        // 是原子的，写满即整行落盘；若内核给出短写，说明"整行原子"这个前提
                        // 不成立，必须当场知道，而不是让后面那条"每行恰好一次"的断言去猜。
                        let mut f = &*file;
                        let n = f.write(line.as_bytes()).expect("写");
                        assert_eq!(n, line.len(), "整行必须一次写完（O_APPEND 原子性前提）：{}", &line[..20]);
                        written.store(i + 1, Ordering::SeqCst);
                    }
                });
            }

            // 等每个写者都进入"正在写"的状态，再开始轮转（见上面 WARMUP 的说明）。
            while written.iter().any(|w| w.load(Ordering::SeqCst) < WARMUP_LINES_PER_THREAD) {
                if written.iter().any(|w| w.load(Ordering::SeqCst) >= MAX_LINES_PER_THREAD) {
                    panic!("写者在上限内未能全部进入写入状态，测试前提不成立");
                }
                std::thread::yield_now();
            }

            for round in 0..ROTATIONS {
                log.rotate().unwrap_or_else(|e| panic!("第 {round} 轮轮转失败: {e:#}"));
                std::thread::yield_now();
            }

            stop.store(true, Ordering::SeqCst);
        });

        // 把链上所有文件的行收集起来，与"写者声称写完的行"做**逐行相等**比较：
        // 丢一行、重复一行、或者写出半行，三种都会让这个比较失败。
        let mut seen: Vec<String> = Vec::new();
        for entry in fs::read_dir(&dir).expect("读目录") {
            let p = entry.expect("entry").path();
            if p.is_file() {
                seen.extend(read(&p).lines().map(|s| s.to_string()));
            }
        }
        let mut expected: Vec<String> = Vec::new();
        for (t, count) in written.iter().enumerate().take(THREADS) {
            for i in 0..count.load(Ordering::SeqCst) {
                expected.push(format!("t{t}-{i:06}xxxxxxxxxxxxxxxxxxxxxx"));
            }
        }
        seen.sort();
        expected.sort();
        assert_eq!(
            seen.len(),
            expected.len(),
            "行数必须完全一致（丢行或重复都会在这里或下面的逐行比较里暴露）：\
             实际 {} 行 / 期望 {} 行\n实际(前 20): {:?}",
            seen.len(),
            expected.len(),
            seen.iter().take(20).collect::<Vec<_>>()
        );
        assert_eq!(seen, expected, "每一行都必须恰好出现一次，且不出现半行");
    }

    /// 不可写目录 ⇒ 响亮失败（I4），且报错要说清是哪个路径。
    /// 以 root 运行时 0o555 对 DAC 无约束力，构造不成立——沿用仓库既有的跳过惯例
    /// （`ownership::root_bypasses_dac_skip`），不把断言改弱。
    #[test]
    fn open_fails_loudly_when_the_directory_is_not_writable() {
        if crate::ownership::root_bypasses_dac_skip("open_fails_loudly_when_the_directory_is_not_writable") {
            return;
        }
        let dir = temp_dir("unwritable");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("设只读");
        let path = dir.join("runner.log");

        let err = LogRotation::open(&path, 1024, 2).expect_err("只读目录下必须失败");
        let msg = format!("{err:#}");
        assert!(msg.contains("runner.log"), "报错要指出具体路径，实际: {msg}");

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("恢复");
    }

    /// 日志目录不存在时拒绝（而不是"顺手帮你建一个"）：路径写错时自动建目录会把"配错了"
    /// 变成一个看起来正常的新位置，日志悄悄落到没人看的地方。
    #[test]
    fn open_refuses_a_missing_directory_instead_of_creating_it() {
        let dir = temp_dir("missing");
        let path = dir.join("nope").join("runner.log");

        let err = LogRotation::open(&path, 1024, 2).expect_err("目录不存在必须失败");
        assert!(format!("{err:#}").contains("日志目录不存在"), "错误信息应当说明目录不存在: {err:#}");
        assert!(!dir.join("nope").exists(), "不该顺手把目录建出来");
    }

    /// `backups = 0` / `max_bytes = 0` 是配置错误，不是"最小值"：前者会让轮转退化成删日志，
    /// 必须当场拒绝而不是在轮转时静默丢数据。
    #[test]
    fn open_rejects_degenerate_limits() {
        let dir = temp_dir("degenerate");
        let path = dir.join("runner.log");
        assert!(LogRotation::open(&path, 1024, 0).is_err(), "backups=0 必须被拒绝");
        assert!(LogRotation::open(&path, 0, 3).is_err(), "max_bytes=0 必须被拒绝");
    }

    /// 相对路径必须被拒绝：它相对 CWD，而 CWD 随启动方式而变（launchd 的
    /// `WorkingDirectory` / `start.sh` 的 cwd / 手工跑），同一个 runner.toml 会把日志写到
    /// 三个不同位置而**三者都不报错**。跟"不自动建目录"是同一条纪律。
    #[test]
    fn open_rejects_relative_log_paths() {
        let err = LogRotation::open("runner.log", 1024, 2).expect_err("相对路径必须被拒绝");
        let msg = format!("{err:#}");
        assert!(msg.contains("绝对路径"), "报错要说清是路径形态的问题，实际: {msg}");
        assert!(LogRotation::open("logs/runner.log", 1024, 2).is_err(), "带目录的相对路径同样拒绝");
    }

    // ── 轮转失败路径（2026-09-30 reviewer blocker 的回归）──────────────────────────

    /// 🔴 **反证核心**：轮转在"建新文件"那一步失败时，**磁盘上必须什么都没动**。
    ///
    /// 这条钉的是那个 blocker：旧实现是"先搬编号链、最后才建新文件"。一旦建文件失败
    /// （ENOSPC / EACCES / EMFILE，磁盘满是这台机器上真实发生过的形态——runner-pool-3 就因为
    /// 磁盘被 disable 过），`path` 已经被改名成 `.1`，而 fd 还指着它；此后每一次重试都会
    /// 把**活日志**沿编号链往后挪一格，`backups` 拍之后被 `remove_file` 直接删掉——日志彻底
    /// 消失、还占着磁盘，连报错本身都写进那个看不见的 inode。
    ///
    /// 撤销修法（把建文件挪回链搬动之后）→ 本用例会在 `expect_err` 上就变红：那种顺序下
    /// 障碍挡不住它（它建的是 `runner.log` 本身，不是暂存名），`rotate()` 反而"成功"了，
    /// 而它成功的方式恰恰是把活日志搬走——这正是 blocker。
    ///
    /// 【为什么不用"把目录 chmod 0555"来造这个失败】试过，**测不到**：`rename` 同样需要
    /// 目录的写权限，0555 会让第 5 步的 rename 先失败，于是磁盘上什么都没动、断言全绿——
    /// 一个在旧实现下也通过的用例，等于没有钉住任何东西（实测：回退到旧顺序后该用例仍绿）。
    /// 必须注入一个"只挡建文件、不挡同目录 rename"的故障，这里用**把暂存名占成一个目录**：
    /// `open(O_CREAT)` 得到 EISDIR，而目录内任何 rename 都不受影响。它对应的真实故障形态是
    /// ENOSPC / EDQUOT（建新 inode 才需要配额，rename 只要目录项）。
    #[test]
    fn rotate_failure_leaves_everything_untouched_and_then_self_heals() {
        let dir = temp_dir("rotate-fail");
        let path = dir.join("runner.log");
        let mut log = LogRotation::open(&path, 10, 3).expect("打开");
        log.write_all(b"BEFORE-FAILURE\n").expect("写");
        let before = read(&path);

        let obstruction = staged_path(&path);
        fs::create_dir(&obstruction).expect("把暂存名占成一个目录");
        let err = log.rotate().expect_err("建不出新文件时 rotate 必须返回 Err");
        assert!(format!("{err:#}").contains("runner.log"), "报错要点名路径: {err:#}");

        // 🔴 关键断言：磁盘上一切照旧——当前文件还在、内容没变、没有任何编号备份（活日志没被挪走）。
        assert_eq!(read(&path), before, "轮转失败绝不能把当前文件搬走或改动它");
        assert_eq!(
            backup_names(&dir, "runner.log"),
            Vec::<String>::new(),
            "轮转失败不该产生任何编号备份（旧实现会把活日志改名成 .1）"
        );

        // 故障消失后必须能自愈把这次轮转做完：下一次 maybe_rotate 正常轮转。
        fs::remove_dir(&obstruction).expect("撤掉障碍");
        assert!(log.maybe_rotate().expect("恢复后应当能正常轮转"), "恢复后应当完成轮转");
        assert_eq!(read(&dir.join("runner.log.1")), before, "上一份内容应当完整进入 .1");
        assert_eq!(log.size().expect("size"), 0, "新的当前文件应当从 0 开始");
    }

    /// 🔴 **反证核心**：当前文件不在位（上一次轮转没做完 / 有人从外部动了路径）时，
    /// `maybe_rotate` 必须**重建当前文件并重新对齐**，而且**不动编号链**。
    ///
    /// 这条钉的是 blocker 的另一半：旧实现没有任何自愈，`size()` 走 `fstat(self.file)`（不是
    /// 按路径 stat），所以它会一直认为"文件还是那么大"并反复进入 `rotate()`，把活日志一步步
    /// 推向链尾删掉。撤销 `repin_current_file` 的调用 → 本用例第一拍就红。
    ///
    /// ⚠️ **上限必须开得比内容小**，这不是随手取的数：真实事故里活日志正是因为超限才去轮转，
    /// 所以"当前文件不在位"的那一拍，`size()` 仍然 ≥ 上限、`rotate()` 会被**反复重试**。
    /// 若这里给一个 `u64::MAX`，旧实现反而"什么都不做"（未超限），用例照样绿——正是
    /// §㊸ 说的"更笨的实现也能通过"。所以下面既断言第一拍的自愈，又往后多跑几拍，
    /// 钉住"后续每一拍都不得把活日志推向链尾"。
    #[test]
    fn missing_current_file_is_rebuilt_by_self_heal_without_touching_the_chain() {
        let dir = temp_dir("self-heal");
        let path = dir.join("runner.log");
        // 上限 10 字节，内容 17 字节 ⇒ 超限，模拟"上一拍轮转失败后"的真实状态。
        let mut log = LogRotation::open(&path, 10, 3).expect("打开");
        log.write_all(b"KEEP-ME-AND-MORE\n").expect("写");

        // 模拟半成品状态：当前文件被挪成 .1，而 self.file 的 fd 仍指着那个 inode。
        fs::rename(&path, dir.join("runner.log.1")).expect("模拟半成品状态");
        assert!(!path.exists(), "前提：当前文件此刻不存在");

        let rotated = log.maybe_rotate().expect("自愈本身不该失败");
        assert!(!rotated, "自愈不是一次轮转（不该推进编号链、也不该报告转过）");
        assert!(path.exists(), "当前文件必须被重建出来");
        assert_eq!(read(&path), "", "重建出来的当前文件应当是空的");
        assert_eq!(read(&dir.join("runner.log.1")), "KEEP-ME-AND-MORE\n", "被挪走的那份内容必须原样留着，且不被推进成 .2");

        // 再跑好几拍（超过 backups）：旧实现在这里会把 .1 沿链推到底、最后 remove_file 掉。
        for tick in 0..(3 + 3) {
            log.maybe_rotate().unwrap_or_else(|e| panic!("第 {tick} 拍不该失败: {e:#}"));
        }
        assert_eq!(
            read(&dir.join("runner.log.1")),
            "KEEP-ME-AND-MORE\n",
            "重建之后每一拍都不该再动编号链——活日志被推向链尾删掉正是 blocker 的破坏形态"
        );
        assert!(path.exists(), "当前文件必须一直在位");

        // 新的句柄确实指向新文件：从这里写进去的内容落在当前文件，而不是那份 .1。
        log.write_all(b"AFTER-REPAIR\n").expect("写");
        assert_eq!(read(&path), "AFTER-REPAIR\n", "自愈后写入应当落在重建出来的当前文件里");
        assert_eq!(read(&dir.join("runner.log.1")), "KEEP-ME-AND-MORE\n", "旧文件不该被继续写入");
    }

    /// 正对照：**没有**半成品状态时，自愈不该做任何事（不能变成"每拍都重建一次文件"，
    /// 那会把日志不断切碎）。
    #[test]
    fn self_heal_is_a_noop_when_everything_is_in_place() {
        let dir = temp_dir("self-heal-noop");
        let path = dir.join("runner.log");
        let mut log = LogRotation::open(&path, u64::MAX, 3).expect("打开");
        log.write_all(b"STAYS\n").expect("写");
        let ino_before = fs::metadata(&path).expect("stat").ino();

        assert!(!log.maybe_rotate().expect("maybe_rotate"), "没超限也不该轮转");
        assert_eq!(fs::metadata(&path).expect("stat").ino(), ino_before, "自愈不该替换掉当前文件");
        assert_eq!(read(&path), "STAYS\n", "内容必须原样");
    }

    /// 容器判据（`reject_in_container`）：配了 `[logs]` 却在容器里 ⇒ 拒绝，且报错说清该怎么做。
    ///
    /// 判据是**入参**而不是函数里的全局探测，所以这里不需要造一个 `/.dockerenv`（那要 root、
    /// 还会污染机器），也不会因为 CI 恰好跑在容器里而行为漂移。撤销这个函数里的 `bail!`
    /// （改成永远 `Ok(())`）→ 第一条断言红。
    #[test]
    fn container_configuration_conflict_is_rejected_with_actionable_message() {
        let path = PathBuf::from("/srv/forge/runner.log");
        let err = reject_in_container(&path, true).expect_err("容器里配了 [logs] 必须拒绝");
        let msg = format!("{err:#}");
        assert!(msg.contains("--log-opt"), "必须给出正确的替代做法: {msg}");
        assert!(msg.contains("docker logs"), "必须说清接管会破坏什么: {msg}");
        assert!(msg.contains("/srv/forge/runner.log"), "必须点名配置里的路径: {msg}");

        // 正对照：非容器下这条判据必须放行（否则所有 macOS 机器都起不来了）。
        reject_in_container(&path, false).expect("非容器环境下不该拦");
    }

    /// 没配 `[logs]` 时接线入口必须**什么都不做**（Docker 路径的安全前提，与 config 层那条
    /// 同源，但这里测的是 `take_over_own_log` 本身真的走 `None` 分支、不碰 fd）。
    #[test]
    fn take_over_own_log_is_a_noop_without_configuration() {
        let handle = take_over_own_log(&LogsConfig::default()).expect("未配置不该失败");
        assert!(handle.is_none(), "没配 [logs].file 时不能接管 stdio");
    }

    /// 归档名在同一秒内重复调用时不能互相覆盖（两次 `open` 之间文件又超限）。
    #[test]
    fn archive_names_do_not_collide_within_the_same_second() {
        let dir = temp_dir("archive-collision");
        let path = dir.join("runner.log");
        fs::write(&path, "a".repeat(2048)).expect("预置 1");
        let log = LogRotation::open(&path, 1024, 2).expect("第一次归档");
        drop(log);

        fs::write(&path, "b".repeat(2048)).expect("预置 2");
        let _log = LogRotation::open(&path, 1024, 2).expect("第二次归档");

        let archives = archive_names(&dir, "runner.log");
        assert_eq!(archives.len(), 2, "两次归档必须各留一份，实际: {archives:?}");
        let bodies: Vec<String> = archives.iter().map(|n| read(&dir.join(n))).collect();
        assert!(bodies.iter().any(|b| b.starts_with('a')), "第一份归档内容要还在");
        assert!(bodies.iter().any(|b| b.starts_with('b')), "第二份归档内容要还在");
    }

    // ────────────────────────────────────────────────────────────────────────────
    // 接管 fd1/fd2 的端到端测试
    //
    // 上面那些用例全是**纯文件**层面的：它们拿不到"写入是不是真的走 fd1、轮转之后还跟不跟"
    // 这个不变量，而那恰恰是整个方案的正确性前提（见文件头「关键机制」）。所以这两条必须
    // **真的去 dup2**。
    //
    // 为什么必须是子进程：`dup2` 改的是**进程级** fd 表，在 `cargo test` 自己的进程里做会把
    // libtest 的输出劫持进日志文件，而且测试是并行线程的，影响面不可控。所以父用例
    // （[`stdio_takeover_makes_fd1_fd2_and_tracing_follow_rotation`]）只负责"再执行自己一次 +
    // 检查产物"，真正做接管的动作放在子用例 [`stdio_takeover_child`] 里。
    //
    // 子用例在父进程里也会被 libtest 正常选中并执行一次——那时环境变量没设，它**立即返回**，
    // 什么都不做。这个"同一个函数、两种身份"的写法是必要的：集成测试（`tests/`）拿不到本
    // 模块的私有 API（forge-runner 没有 lib target），所以只能靠 bin 自己的单测二进制重入。
    // ────────────────────────────────────────────────────────────────────────────

    /// 父进程传给子进程的目录（子进程把日志写在这里）。
    const CHILD_DIR_ENV: &str = "FORGE_RUNNER_STDIO_TAKEOVER_DIR";
    /// 子用例在测试二进制里的完整路径（`--exact` 用它做精确过滤）。
    const CHILD_TEST_NAME: &str = "logging::tests::stdio_takeover_child";

    /// "只有 fd2 落后"那条用例的目录。**必须与上面那个分开**：两条子用例如果共用一个目录，
    /// 后跑的会看见前一条留下的 `runner.log` / `.1`，断言就成了"两条互相污染的用例"。
    const CHILD_DIR_ENV_FD2: &str = "FORGE_RUNNER_STDIO_FD2_LAG_DIR";
    /// 对应的子用例名。
    const CHILD_TEST_NAME_FD2: &str = "logging::tests::stdio_fd2_lag_child";

    /// 反证核心（`dup2` 接管）：在**子进程**里接管 fd1/fd2，然后断言
    /// `println!` / `eprintln!` / `tracing` 三路输出都落在受管文件里，且**轮转之后 fd1 跟着走**
    /// （新标记出现在新的 `runner.log` 里、旧标记留在 `runner.log.1` 里）。
    ///
    /// 这一条是"3.14GB 那个文件为什么不再增长"的机械证据：只要轮转后 fd1 指向新 inode，
    /// 外部重定向留下的旧 inode 就没有任何 writer 了。
    ///
    /// 手工验证过撤销修法会让它变红：
    /// * 把 `rotate()` 里 `if self.stdio_owned { self.take_over_stdio()?; }` 删掉 →
    ///   `MARK-*-AFTER` 会落在 `runner.log.1` 而不是 `runner.log`，断言失败（这正是
    ///   "内部 rename 轮转但 fd1 不跟随"那个失效形态，产物看起来像"新日志是空的"）；
    /// * 把 `take_over_stdio` 改成一个只记录路径、不 `dup2` 的空实现 → 所有标记都进子进程的
    ///   管道（被父进程捕获），日志文件里一个标记都没有，断言失败。
    #[test]
    fn stdio_takeover_makes_fd1_fd2_and_tracing_follow_rotation() {
        let dir = temp_dir("stdio-takeover");
        let exe = std::env::current_exe().expect("取当前测试二进制路径");

        let output = std::process::Command::new(&exe)
            .args(["--exact", CHILD_TEST_NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD_DIR_ENV, &dir)
            .output()
            .expect("再执行自己一次失败");

        let child_log = read(&dir.join("runner.log"));
        let child_backup = read(&dir.join("runner.log.1"));
        let child_stdout = String::from_utf8_lossy(&output.stdout).to_string();

        // 失败时把子进程的现场打出来，否则看到的只是一句断言，还得手工重跑才能知道差在哪。
        assert!(
            output.status.success(),
            "子进程（做 dup2 接管的那半）应当成功退出，实际 {:?}\n\
             ---- 子进程 stdout ----\n{child_stdout}\n\
             ---- 子进程 stderr ----\n{}\n\
             ---- runner.log ----\n{child_log}\n\
             ---- runner.log.1 ----\n{child_backup}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );

        // 1) 轮转之前的三种输出都落在**被轮转走的那一份**里（println!/eprintln!/tracing 三路
        //    都确实写进了受管文件，而不是各自跑偏）。
        for marker in ["MARK-PRINTLN-BEFORE", "MARK-EPRINTLN-BEFORE", "MARK-TRACING-BEFORE"] {
            assert!(
                child_backup.contains(marker),
                "{marker} 应当出现在轮转前的 runner.log.1 里（三路输出都必须进受管文件），\
                 实际 runner.log.1 内容:\n{child_backup}"
            );
        }

        // 2) 🔴 轮转之后的输出落在**新的当前文件**里 —— fd1/fd2 真的跟着轮转走了。
        for marker in ["MARK-PRINTLN-AFTER", "MARK-EPRINTLN-AFTER", "MARK-TRACING-AFTER"] {
            assert!(
                child_log.contains(marker),
                "{marker} 应当出现在轮转后的新 runner.log 里（轮转必须重新 dup2，否则 fd1 还指着\
                 被改名成 .1 的旧 inode，新文件永远是空的），实际 runner.log 内容:\n{child_log}"
            );
        }

        // 3) 反证"接管"不是"顺手 tee 一份"：子进程自己的 stdout（父进程捕获到的那个管道）
        //    不该出现任何标记——出现即说明我们只是又写了一份，而不是把 fd1 真的换掉了。
        for marker in ["MARK-PRINTLN-BEFORE", "MARK-TRACING-AFTER"] {
            assert!(
                !child_stdout.contains(marker),
                "{marker} 不该出现在子进程的原始 stdout 上——接管是把 fd1 换掉，不是同时保留一份；\
                 实际子进程 stdout:\n{child_stdout}"
            );
        }
    }

    /// 真正的接管动作，只在这个进程是"被父用例拉起的子进程"时才执行。
    ///
    /// 结束时 `std::process::exit(0)`：此时本进程的 fd1/fd2 已经指向日志文件，libtest 的收尾
    /// 输出会写进日志文件（无害但会污染断言），而且我们不需要它——直接退出最省事。
    #[test]
    fn stdio_takeover_child() {
        let Ok(dir) = std::env::var(CHILD_DIR_ENV) else {
            // 父进程里被 libtest 正常执行的那一次：什么都不做。
            return;
        };
        let path = PathBuf::from(dir).join("runner.log");

        let mut log = LogRotation::open(&path, 4096, 4).expect("打开日志");
        log.take_over_stdio().expect("接管 stdout/stderr");

        // tracing 装配在**接管之后**，跟生产接线顺序一致（见文件头 I5：这样早期失败也在
        // 同一个文件里）。默认 writer 就是 stdout ⇒ 走 fd1 ⇒ 落进受管文件。
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
            .init();

        println!("MARK-PRINTLN-BEFORE");
        eprintln!("MARK-EPRINTLN-BEFORE");
        tracing::info!("MARK-TRACING-BEFORE");
        // tracing 是异步写 stdout 的缓冲吗？不是——`fmt` 默认 writer 是 `Stdout`，
        // 行缓冲，`println!` 与它都按行落盘。这里显式 flush 一次，避免"标记还在缓冲里、
        // 轮转把它带到新文件去"这种与轮转无关的假红。
        std::io::Write::flush(&mut std::io::stdout()).expect("flush stdout");

        // 写够 4096 字节再把当前文件顶过阈值（同样经 fd1）。
        for i in 0..600 {
            println!("filler-{i:04}-xxxxxxxxxxxxxxxxxxxx");
        }
        assert!(log.maybe_rotate().expect("maybe_rotate"), "写满之后应当越过阈值并轮转");

        println!("MARK-PRINTLN-AFTER");
        eprintln!("MARK-EPRINTLN-AFTER");
        tracing::info!("MARK-TRACING-AFTER");
        std::io::Write::flush(&mut std::io::stdout()).expect("flush stdout");
        std::io::Write::flush(&mut std::io::stderr()).expect("flush stderr");

        std::process::exit(0);
    }

    // ── "只有 fd2 落后" 的回归（2026-10-01 reviewer minor 4）─────────────────────────

    /// 🔴 **反证核心**：`take_over_stdio` 是两个独立的 `dup2`，只成功一个（第二个被 EINTR 打断）
    /// 会留下"fd1 对、fd2 错"的状态。健康检查若只看 fd1，就会把它判成"已对齐"而提前返回，
    /// 落后的 fd2 **永远不再修正**——stderr 一直写进被改名成 `.1` 的那份，绕过上限无界增长。
    ///
    /// 同样必须走子进程：`dup2` 改的是进程级 fd 表，在 `cargo test` 自己的进程里做会把 libtest
    /// 的输出劫持掉。
    #[test]
    fn stdio_health_check_must_scan_fd2_and_not_only_fd1() {
        let dir = temp_dir("stdio-fd2-lag");
        let exe = std::env::current_exe().expect("取当前测试二进制路径");

        let output = std::process::Command::new(&exe)
            .args(["--exact", CHILD_TEST_NAME_FD2, "--nocapture", "--test-threads=1"])
            .env(CHILD_DIR_ENV_FD2, &dir)
            .output()
            .expect("再执行自己一次失败");

        let child_log = read(&dir.join("runner.log"));
        let stray = read(&dir.join("stray.log"));

        // 子进程的 fd2 在"落后"那一段指向 stray.log ⇒ 它若 panic，panic 信息也落在 stray.log
        // 而不是我们捕获到的 stderr 里，所以失败现场要把两边都打出来。
        assert!(
            output.status.success(),
            "子进程（造 fd2 落后状态的那半）应当成功退出，实际 {:?}\n\
             ---- 子进程 stdout ----\n{}\n\
             ---- 子进程 stderr ----\n{}\n\
             ---- runner.log ----\n{child_log}\n\
             ---- stray.log（落后那一段的 fd2 指向它，含子进程的 panic）----\n{stray}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        // 前提：落后状态真的造出来过。没有这一条，用例可能靠"其实什么都没发生"蒙混过关。
        assert!(
            stray.contains("MARK-TO-STRAY"),
            "前提不成立：fd2 应当一度落在 stray.log 上，实际 stray.log:\n{stray}"
        );

        // 结论：自愈之后 stderr 必须回到受管日志。
        assert!(
            child_log.contains("MARK-STDERR-REPAIRED"),
            "自愈之后 stderr 必须写进受管日志（fd2 被重新 dup2 回当前文件），实际 runner.log:\n{child_log}"
        );
        // 反证：修复前（健康检查只看 fd1）这一行会**继续**写进 stray.log ⇒ 这是会红的那条断言。
        assert!(
            !stray.contains("MARK-STDERR-REPAIRED"),
            "自愈之后 stderr 不该再写进 stray.log —— 出现它说明 fd2 根本没被修回来，\
             stderr 会继续往那个文件里无界增长。实际 stray.log:\n{stray}"
        );
    }

    /// 造出"只有 fd2 落后"的状态，再交给自愈，然后断言三者重新落在同一个 inode 上。
    ///
    /// 只在被父用例拉起的子进程里执行（环境变量没设时立即返回）。
    #[test]
    fn stdio_fd2_lag_child() {
        let Ok(dir) = std::env::var(CHILD_DIR_ENV_FD2) else {
            return;
        };
        let dir = PathBuf::from(dir);
        let path = dir.join("runner.log");

        // 阈值给到 `u64::MAX`：这条只考"自愈把 fd2 对齐回来"，**故意不让它顺手轮转**，
        // 否则"stderr 进了新文件"到底是自愈的功劳还是轮转搬的，就分不清了。
        let mut log = LogRotation::open(&path, u64::MAX, 3).expect("打开日志");
        log.take_over_stdio().expect("接管 stdout/stderr");

        // 把 fd2 换成另一个文件：这正是"两次 dup2 只成功了第一次"的形态。
        let stray = File::create(dir.join("stray.log")).expect("建 stray.log");
        let rc = unsafe { libc::dup2(stray.as_raw_fd(), libc::STDERR_FILENO) };
        assert!(rc >= 0, "把 fd2 指向 stray.log 失败");
        assert_ne!(
            inode_of_fd(libc::STDERR_FILENO),
            inode_of_path(&path),
            "前提：此刻 fd2 应当已经不在当前日志上"
        );

        // 落一行到 stderr，证明"落后状态"真的生效（它会进 stray.log）。
        eprintln!("MARK-TO-STRAY");
        std::io::Write::flush(&mut std::io::stderr()).expect("flush stderr");

        // 自愈：`maybe_rotate` 每拍先对齐。返回值不看——阈值是 `u64::MAX`，它本来就该返回 false。
        log.maybe_rotate().expect("自愈本身不该失败");

        let path_ino = inode_of_path(&path);
        assert_eq!(inode_of_fd(libc::STDOUT_FILENO), path_ino, "fd1 必须仍在当前日志上");
        assert_eq!(
            inode_of_fd(libc::STDERR_FILENO),
            path_ino,
            "🔴 fd2 必须被修回当前日志——健康检查只看 fd1 的实现在这里红"
        );

        eprintln!("MARK-STDERR-REPAIRED");
        std::io::Write::flush(&mut std::io::stderr()).expect("flush stderr");

        // `std::process::exit` 而不是正常返回：`stray` 的 `File` 不该在此刻析构（它会 close 掉
        // 那个 fd），而且这里也不需要 libtest 的收尾输出——它现在会写进受管日志。
        std::process::exit(0);
    }

    /// Bug 2c 回归：使用每次 write/flush 均返回 `ENOSPC` 的 mock writer 验证：
    /// 1. `IgnoreIoErrorWriter` 吞掉 ENOSPC 并返回 Ok，正常 `Vec<u8>` 完整写出不丢字节；
    /// 2. 装配 `tracing_subscriber::fmt().with_writer(IgnoreIoErrorMakeWriter).log_internal_errors(false)`，
    ///    在正常调用及 panic unwind 期间的 `Drop` 析构函数内发送 `tracing::warn!` 均零二次 panic。
    #[test]
    fn ignore_io_error_writer_and_tracing_survive_enospc_even_during_drop_unwind() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct EnospcMakeWriter {
            attempts: Arc<AtomicUsize>,
        }

        struct EnospcWriter {
            attempts: Arc<AtomicUsize>,
        }

        impl Write for EnospcWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for EnospcMakeWriter {
            type Writer = EnospcWriter;

            fn make_writer(&'a self) -> Self::Writer {
                EnospcWriter { attempts: Arc::clone(&self.attempts) }
            }
        }

        // 正对照：底层正常可写时，IgnoreIoErrorWriter 必须完整写出全部字节。
        let mut normal_buf = Vec::new();
        {
            let mut w = IgnoreIoErrorWriter::new(&mut normal_buf);
            w.write_all(b"hello-forge\n").expect("正常写入不应报错");
            w.flush().expect("正常 flush 不应报错");
        }
        assert_eq!(normal_buf, b"hello-forge\n");

        // 故障对照：底层持续返回 ENOSPC 时，write / write_all / flush 全部安全降级不报错。
        let direct_attempts = Arc::new(AtomicUsize::new(0));
        {
            let mut w = IgnoreIoErrorWriter::new(EnospcWriter { attempts: Arc::clone(&direct_attempts) });
            assert_eq!(w.write(b"abc").expect("ENOSPC write 应被吞掉"), 3);
            w.write_all(b"def").expect("ENOSPC write_all 应被吞掉");
            w.flush().expect("ENOSPC flush 应被吞掉");
        }
        assert!(direct_attempts.load(Ordering::SeqCst) >= 2, "必须确实尝试写入底层 writer");

        // 核心回归：tracing 在 panic unwind 的 Drop 内写 ENOSPC writer 绝不触发二次 panic（SIGABRT）。
        struct WarnOnDrop;
        impl Drop for WarnOnDrop {
            fn drop(&mut self) {
                tracing::warn!("析构期模拟满盘写入日志");
            }
        }

        let tracing_attempts = Arc::new(AtomicUsize::new(0));
        let make_writer = IgnoreIoErrorMakeWriter::new(EnospcMakeWriter {
            attempts: Arc::clone(&tracing_attempts),
        });
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(make_writer)
            .log_internal_errors(false)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("正常路径满盘日志");
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = WarnOnDrop;
                panic!("模拟外层首个 panic 以触发 Drop unwinding");
            }));
            assert!(unwound.is_err(), "应安全捕获外层首个 panic 而非因 Drop 二次 panic abort");
        });

        assert!(
            tracing_attempts.load(Ordering::SeqCst) >= 2,
            "正常日志与 Drop unwind 期间日志都应实际经过底层 ENOSPC writer（实际 {} 次）",
            tracing_attempts.load(Ordering::SeqCst)
        );
    }
}
