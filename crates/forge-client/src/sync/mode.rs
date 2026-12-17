//! 跨平台**单一 mode 来源**（docs/design/34 §3.3「文件系统语义」、批次 2.5）。
//!
//! ── 意图 ────────────────────────────────────────────────────────────────────
//! 远程 Linux runner 需要知道哪些文件是**可执行**的（`gradlew`、`.sh`、带 shebang 的构建
//! 脚本）。这个判断在 Unix 上可以直接读文件系统权限位，但在 Windows 上**没有 POSIX 权限位
//! 这一层**：`metadata.permissions().mode()` 给不出"这个文件该是可执行的"这个信息，一律
//! 当成 `0644` 就会让远端 `./gradlew` 直接 `Permission denied`。
//!
//! ⇒ 所以引入本模块：**对 Git tracked 文件读 index mode**（Git 用 `100755` 表达可执行、
//! `120000` 表达符号链接），四个消费点（manifest / watch / changeset / full tar）全部只经
//! `resolve_file_mode` 这一个函数取 mode，因此**同一个路径在四条路径上必然得到同一个值**。
//! 这不是"多一个 mode 来源"，而是把原来散在三处（`manifest.rs` 两处、
//! `watch/engine.rs` 一处）各自 `unix_mode(metadata)` 的写法收成一个入口。
//!
//! ── 两个平台各自"哪一份才是真值" ────────────────────────────────────────────
//! | | tracked 文件 | 未 tracked 文件 |
//! |---|---|---|
//! | unix | `index_mode | 文件系统 mode`（**并集**，见下） | 文件系统 mode（与既有行为逐字一致） |
//! | 非 unix | index mode | 显式入口（`gradlew`）→ shebang → `0644` |
//!
//! unix 取并集而不是"index 优先"，是因为两者都可能带有人没提交的信息，而**丢掉可执行位
//! 的代价是不对称的**：
//! - `chmod +x` 之后没 `git add`：index 仍是 `100644`，文件系统是 `0755` —— 用户当下的
//!   意图就是"让它可执行"，以 index 为准会让远端构建挂掉（这是既有行为，不能回归）；
//! - 反过来 index 是 `100755` 而工作区被去掉了 x 位：以文件系统为准会让远端挂掉。
//!
//! 并集（`index | fs`）对这两种情况都给出"可执行"，**只会加可执行、绝不会减**，因此对既有
//! Unix 行为是零回归，同时让 index 里记着的可执行位在任何平台上都不会丢。
//!
//! ── 符号链接的**身份** ─────────────────────────────────────────────────────
//! `120000` 在这里还有第二个作用：它是"这个路径是一个符号链接"的**跨平台身份**。Windows
//! 上 `core.symlinks=false`（不带 Developer Mode 的默认值）时，Git 会把符号链接**检出成一个
//! 普通文件，内容就是链接目标字符串**——此时本机 `is_symlink()` 是 `false`，只看文件系统
//! 会把那条路径当普通文件、把目标字符串当文件内容**静默传上去**，远端就多出一个内容为
//! `../foo` 的普通文件（docs/design/34 §3.3 明确禁止这种静默）。
//! ⇒ `symlink_materialized_as_file` 用 index 的 `120000` 识别这个失配，调用方据此**明确失败**。

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
#[cfg(not(unix))]
use anyhow::bail;

/// Git index 里我们真正需要区分的 mode（其余值——例如 `160000` gitlink——本模块不解释）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexMode {
    /// `100644`。
    RegularFile,
    /// `100755`。
    ExecutableFile,
    /// `120000`：**符号链接身份**（Git 用 mode 位表达"这是个链接"，不是权限位）。
    Symlink,
}

impl IndexMode {
    fn parse(raw: &[u8]) -> Option<Self> {
        match raw {
            b"100644" => Some(IndexMode::RegularFile),
            b"100755" => Some(IndexMode::ExecutableFile),
            b"120000" => Some(IndexMode::Symlink),
            _ => None,
        }
    }

    /// 该条目作为普通文件时对应的 POSIX 权限位。`Symlink` 没有"权限位"语义，返回 `0o644`
    /// 只是为了不让调用方拿到一个无意义的数——真正该做的是先按 `Symlink` 分支处理掉。
    pub(crate) fn as_posix_mode(self) -> u32 {
        match self {
            IndexMode::RegularFile | IndexMode::Symlink => 0o644,
            IndexMode::ExecutableFile => 0o755,
        }
    }
}

/// index 是怎么来的——决定"读不到 index"要不要当成错误（见 `ensure_mode_source_trustworthy`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexSource {
    /// `git ls-files` 成功。
    Loaded,
    /// git 明确说"不是仓库"——**合法情况**（forge 不要求工程必须是 git 仓库）。
    NotARepository,
    /// git 不在 PATH / 超时 / 其它无法归因的失败 ⇒ 我们**不知道** index 是什么。
    Unavailable(String),
}

/// 一次同步内复用的 Git index 视图（`路径 → IndexMode`）。
///
/// 生命周期：每个计划构建读一次（一次 `git ls-files --stage -z` 子进程），不逐文件查询。
#[derive(Debug, Clone)]
pub(crate) struct GitIndex {
    by_path: BTreeMap<String, IndexMode>,
    /// 只差大小写的兄弟路径（`Foo.txt → foo.txt`），**装载时预计算一次**。
    /// 不在这里做就是每个被 walk 的文件扫一遍全表——5 万文件的工程会变成 O(n²)。
    case_twins: BTreeMap<String, String>,
    source: IndexSource,
}

impl GitIndex {
    /// 读工程根的 Git index。**尽力而为**：读不到就返回空表 + 记录原因，不在这里报错——
    /// 要不要把"读不到"升级成失败，交给 `ensure_mode_source_trustworthy` 按平台决定。
    pub(crate) fn load(project_root: &Path) -> Self {
        match read_index(project_root) {
            Ok(by_path) => GitIndex::from_entries(by_path, IndexSource::Loaded),
            Err(IndexReadError::NotARepository) => GitIndex::from_entries(BTreeMap::new(), IndexSource::NotARepository),
            Err(IndexReadError::Unavailable(msg)) => GitIndex::from_entries(BTreeMap::new(), IndexSource::Unavailable(msg)),
        }
    }

    /// 空表（不算"读到了"）——给测试用。
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        GitIndex::from_entries(BTreeMap::new(), IndexSource::NotARepository)
    }

    /// index 是怎么来的。两个平台都会读它：非 unix 用它决定"读不到"要不要硬失败，unix 用它
    /// 决定要不要留一行诊断（见 `ensure_mode_source_trustworthy`）。
    pub(crate) fn source(&self) -> &IndexSource {
        &self.source
    }

    #[cfg(any(not(unix), test))]
    pub(crate) fn is_loaded(&self) -> bool {
        matches!(self.source, IndexSource::Loaded)
    }

    fn from_entries(by_path: BTreeMap<String, IndexMode>, source: IndexSource) -> Self {
        let case_twins = build_case_twins(&by_path);
        GitIndex { by_path, case_twins, source }
    }

    /// **精确**（大小写敏感）查找。刻意不做大小写折叠：逻辑路径与 index 路径都是 POSIX 风格
    /// 的 `/` 分隔路径，折叠会让 `Foo.txt` 悄悄命中 `foo.txt` 的 mode，从而把"大小写不敏感
    /// 文件系统上两个条目其实是同一个文件"这件事藏起来（见 `case_twin` 与
    /// `manifest.rs::ensure_no_case_collision`）。
    pub(crate) fn mode_of(&self, logical_path: &str) -> Option<IndexMode> {
        self.by_path.get(logical_path).copied()
    }

    /// 在 index 里找一条与本路径**只差大小写**的兄弟（不含它自己）。
    ///
    /// 存在这样的兄弟 ⇒ 这份 checkout 在大小写不敏感的文件系统上（Windows 默认、macOS 默认）
    /// **无法同时表示这两个路径**：工作区里只会有一份文件，两条 index 条目都映射到它。此时
    /// 继续同步就是在猜"这条路径到底是哪一个文件"，必须明确失败而不是随机命中一个。
    ///
    /// 常见路径走预计算表（O(log n)）；只有"本路径不在 index 里、或大小写与 index 不同"时才
    /// 回落到一次线性扫描，而那一档只在确实存在大小写冲突的 index 上才会走到。
    pub(crate) fn case_twin(&self, logical_path: &str) -> Option<&str> {
        if let Some(twin) = self.case_twins.get(logical_path) {
            return Some(twin.as_str());
        }
        if self.case_twins.is_empty() {
            return None;
        }
        let needle = logical_path.to_ascii_lowercase();
        self.by_path
            .keys()
            .find(|k| k.as_str() != logical_path && k.to_ascii_lowercase() == needle)
            .map(String::as_str)
    }

    /// index 里是否存在两条**只差大小写**的路径（不预设当前文件系统敏不敏感，只报事实）。
    #[cfg(test)]
    pub(crate) fn has_case_collision(&self) -> bool {
        !self.case_twins.is_empty()
    }

    /// 本路径是否属于一组大小写冲突。
    #[cfg(test)]
    pub(crate) fn is_case_colliding(&self, logical_path: &str) -> bool {
        self.case_twins.contains_key(logical_path)
    }
}

/// 预计算"只差大小写的兄弟"关系。同一组里超过两条（`Foo`/`foo`/`FOO`）时每条都拿到一个兄弟。
fn build_case_twins(by_path: &BTreeMap<String, IndexMode>) -> BTreeMap<String, String> {
    let mut folded: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in by_path.keys() {
        folded.entry(path.to_ascii_lowercase()).or_default().push(path.as_str());
    }
    let mut twins = BTreeMap::new();
    for group in folded.values() {
        if group.len() < 2 {
            continue;
        }
        for path in group {
            if let Some(other) = group.iter().find(|candidate| *candidate != path) {
                twins.insert((*path).to_string(), (*other).to_string());
            }
        }
    }
    twins
}

/// 两条路径在本机是不是**同一个目录项**——判据必须**不跟随符号链接**。
///
/// 🔴 为什么"不跟随"是要紧的（reviewer 2026-09-14 指出，已修）：`Foo.txt` 与 `foo.txt` 完全
/// 可能是**两条各自独立的符号链接、指向同一个目标**。用 `metadata()`（unix）或
/// `canonicalize()`（非 unix）都会跟随到目标上 ⇒ 两者 `dev`+`ino` 相同 ⇒ 被判成"同一个文件"
/// ⇒ **凭空造出一个大小写冲突失败**，把一次本来完全正常的同步拦下来。而"两条软链指向同一处"
/// 在 iOS framework 骨架（`Versions/Current/Headers`）那类结构里很常见。
///
/// unix：`symlink_metadata`（= `lstat`，读的是目录项自身）+ `dev`/`ino`。
/// 非 unix：标准库没有 `ino` 可用，改用**目录项探针**——看这个目录里与这两个名字
/// （大小写折叠后）匹配的**真实目录项**有几个：只有一个 ⇒ 本机分不开这两个名字 ⇒ 同一个文件；
/// 有两个 ⇒ 本机分得开（大小写敏感），两条是独立文件。这个探针同样只看目录项自身、不跟随软链。
///
/// 取不到元数据 / 读不了目录 ⇒ `false`（判成"不是同一个文件"，即不失败）。这是保守方向：
/// 宁可漏报一条大小写冲突，也不要在读不到元数据时凭空造出一个失败。
pub(crate) fn same_directory_entry(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        same_directory_entry_without_inode(a, b)
    }
}

/// 非 unix 那一支的实现。在 `test` 下也编出来，这样它在 macOS/Linux 上**也能被跑到**
/// （否则这段逻辑只有类型检查：`cfg(windows)` 那半边在 CI 上不参与运行，写错了要到真机
/// 才发现——见 `scripts/check-windows-client.sh` 文件头对同一件事的说明）。
#[cfg(any(not(unix), test))]
pub(crate) fn same_directory_entry_without_inode(a: &Path, b: &Path) -> bool {
    let (Some(parent_a), Some(parent_b)) = (a.parent(), b.parent()) else { return false };
    let (Some(name_a), Some(name_b)) = (a.file_name(), b.file_name()) else { return false };
    // 父目录用 `canonicalize` 比较：要判定的对象是**条目自身**，父目录不是；而且不解析父目录
    // 的话，`Dir/A.txt` 与 `dir/a.txt` 这种"父目录只差大小写"的冲突会漏报。
    let (Ok(parent_a), Ok(parent_b)) = (std::fs::canonicalize(parent_a), std::fs::canonicalize(parent_b)) else {
        return false;
    };
    if parent_a != parent_b {
        return false;
    }
    // 目录项数量只能回答“目录里有几个同名折叠项”，不能回答调用方传入的两条路径是否
    // 都实际解析成功：在大小写敏感文件系统上，只有 `Foo.txt` 存在时，目录里同样只有一个
    // 折叠项，但这不代表 `foo.txt` 与它是同一个目录项。先用不跟随软链的元数据确认两条
    // 输入都存在，再由目录项数量区分“同一个名字”与“两个独立名字”。
    if std::fs::symlink_metadata(a).is_err() || std::fs::symlink_metadata(b).is_err() {
        return false;
    }
    let fold = |name: &std::ffi::OsStr| name.to_string_lossy().to_lowercase();
    let (folded_a, folded_b) = (fold(name_a), fold(name_b));
    let Ok(entries) = std::fs::read_dir(&parent_a) else { return false };
    // 用 `entry.file_name()` 而不是去 stat 条目 ⇒ 全程不跟随符号链接。
    // 按名字去重：大小写不敏感的文件系统上，两个折叠后同名的查询只会命中一个真实名字。
    let mut matched = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let folded = fold(&entry.file_name());
        if folded == folded_a || folded == folded_b {
            matched.insert(entry.file_name());
        }
    }
    matched.len() == 1
}

enum IndexReadError {
    NotARepository,
    Unavailable(String),
}

/// `git ls-files --stage -z` 的输出解析成 `路径 → IndexMode`。
///
/// 每条记录形如 `<mode> <object> <stage>\t<path>\0`；`-z` 让路径以 NUL 结尾而不是换行，
/// 这样含空格/引号/非 ASCII 的路径不需要 git 的 C 风格转义（否则我们要再实现一遍 unquoting）。
fn parse_index_records(raw: &[u8]) -> BTreeMap<String, IndexMode> {
    let mut out = BTreeMap::new();
    for record in raw.split(|b| *b == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|b| *b == b'\t') else { continue };
        let (meta, path) = record.split_at(tab);
        let path = &path[1..];
        let Some(mode_token) = meta.split(|b| *b == b' ').next() else { continue };
        let Some(mode) = IndexMode::parse(mode_token) else { continue };
        // 非 UTF-8 路径：逻辑路径本身在 `forward_slash_path` 那一步就已经报错了，
        // 这里直接跳过即可（跳过 = 该路径按"未 tracked"处理，不会给出错误的 mode）。
        let Ok(path) = std::str::from_utf8(path) else { continue };
        out.insert(path.to_string(), mode);
    }
    out
}

/// 工程**有没有可能**在一个 Git 工作树里——纯 `stat` 走一遍祖先目录，**不起子进程**。
///
/// 为什么需要它：`git ls-files` 在一个根本不是仓库的目录上也要走一遍祖先查找、启动 git、
/// 打印一句 `fatal: not a git repository`（实测十几毫秒），而**这个代价落在每一次计划构建
/// 上**，包括 watch 的每一个去抖批次。对一个非 git 工程，这是纯开销；而它对**时序敏感**的
/// 调用方不是免费的——本模块 2026-09-14 实测：加上这一次子进程之后，
/// `daemon::server` 那条"重建快照期间不能有新的目录事件"的竞态用例从 1/10 失败变成 9/10
/// 失败（扫一个两文件的临时工程本来只要 1ms 量级，多出来的十几毫秒把窗口撑大了一个数量级）。
///
/// 判据是**保守**的：任一祖先目录有 `.git` 就返回 true ⇒ 老老实实起 git（结果精确）。
/// 只有"一路到文件系统根都没有 `.git`"才返回 false，那时 `git ls-files` 必然报
/// "not a git repository"，跳过与实跑**等价**——不是"猜它大概不是仓库"。
///
/// ⚠️ `GIT_DIR`/`GIT_WORK_TREE` 会改变 git 找仓库的规则（可以指向任意位置，甚至不在祖先
/// 链上）⇒ 只要它们被设置就不走这条捷径。漏了这一条，捷径会把一个**真的**在仓库里的工程
/// 判成不是仓库，而后果是在 Windows 上静默退化成 0644（正是本模块存在的理由）。
fn may_be_inside_a_git_work_tree(project_root: &Path) -> bool {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_WORK_TREE").is_some() {
        return true;
    }
    let mut current = Some(project_root);
    while let Some(dir) = current {
        // `.git` 在普通检出里是目录、在 worktree/submodule 里是文件 ⇒ `exists()` 两种情况都算。
        if dir.join(".git").exists() {
            return true;
        }
        current = dir.parent();
    }
    false
}

/// 构造 `git ls-files --stage -z` 子进程，并固定 C locale。
///
/// `read_index` 需要根据 stderr 区分"不是 git 仓库"与"git 自身故障"（英文原文
/// `not a git repository` / `not a git work tree`）；若继承用户中文 locale，
/// git 会输出本地化文案导致误判为 `Unavailable`。同时已实测 `-z` 模式下固定
/// `LC_ALL=C` / `LANGUAGE=C` 对中文路径名仍原样输出 UTF-8，不做 C 风格转义。
fn git_ls_files_command(project_root: &Path) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command
        .arg("-C")
        .arg(project_root)
        // `--stage` 给出 mode/object/stage 三列；`-z` 给出 NUL 分隔（见 parse_index_records）。
        // 路径**相对 project_root**（git 在没有 `--full-name` 时按当前目录输出），正是我们
        // 需要的形式——逻辑路径也是相对 project_root 的。
        .args(["ls-files", "--stage", "-z"])
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C");
    command
}

fn read_index(project_root: &Path) -> std::result::Result<BTreeMap<String, IndexMode>, IndexReadError> {
    if !may_be_inside_a_git_work_tree(project_root) {
        return Err(IndexReadError::NotARepository);
    }
    let output = match git_ls_files_command(project_root).output() {
        Ok(output) => output,
        Err(err) => return Err(IndexReadError::Unavailable(format!("无法执行 git: {err}"))),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // "不是一个仓库"是**正常答案**（forge 不要求工程必须是 git 仓库），与"git 坏了"分开。
        if stderr.contains("not a git repository") || stderr.contains("not a git work tree") {
            return Err(IndexReadError::NotARepository);
        }
        return Err(IndexReadError::Unavailable(format!("git ls-files 失败 ({}): {}", output.status, stderr.trim())));
    }
    Ok(parse_index_records(&output.stdout))
}

/// 非 unix 上，mode 的**唯一**真相是 index ⇒ index 读不到就不能静默降级。
///
/// 为什么要在非 unix 上专门拦一道：Windows 的 `metadata.permissions().mode()` 给不出可执行位，
/// 读不到 index 时 `resolve_file_mode` 只能回落到 `0644`，而"`gradlew` 变成 0644"的后果是
/// **远端构建在几十秒后才用一句 `Permission denied` 报出来**，那时没人会想到是 mode 的问题。
/// 这正是本仓库那条统领纪律要拦的形状：错了但什么都不响 ⇒ 把它变成会响的东西。
///
/// 不误伤的边界：工程**根本不在 git 工作树里**（`project_root/.git` 不存在）⇒ 合法，放行。
/// 这类工程本来就没有 index，走"显式入口 / shebang / 0644"那一档。
pub(crate) fn ensure_mode_source_trustworthy(project_root: &Path, index: &GitIndex) -> Result<()> {
    #[cfg(unix)]
    {
        // unix 上 mode 的真值来自文件系统，index 读不到**不影响正确性**，所以这里不失败。
        // 但如果"读不到"的原因不是"这不是一个 git 工程"（那完全合法），就值得留一行：它意味着
        // 这个 checkout 的 git 侧有问题（git 不在 PATH、index 损坏……），而后面 bundle 那条
        // 路径大概率也会踩到同一件事——那时候看起来会更像"网络问题"。
        if let IndexSource::Unavailable(detail) = index.source() {
            tracing::warn!(detail = %detail, "读不到 Git index（unix 上 mode 不受影响，但 git 侧很可能也有问题）");
        }
        let _ = project_root;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if !mode_source_must_fail_the_sync(index.is_loaded(), project_root.join(".git").exists()) {
            return Ok(());
        }
        let detail = match index.source() {
            IndexSource::Unavailable(msg) => msg.clone(),
            _ => "git ls-files 没有给出任何条目".to_string(),
        };
        bail!(
            "无法读取 Git index，而本平台的 mode 只有这一个可靠来源: {}\n  \
             Windows 没有 POSIX 权限位，读不到 index 时 `gradlew` 一类入口会以 0644 同步过去，\n  \
             远端构建会以 `Permission denied` 失败（而不是在这里报错）。\n  \
             请确认 git 在 PATH 上、且该路径是一个有效的 Git 工作树；若这个工程本来就不该有\n  \
             `.git`，请把它移除——留着一个读不了的 .git 只会让 mode 判定变成猜测。",
            detail
        )
    }
}

/// 非 unix 平台闸门的**判定本身**，抽成纯函数。
///
/// 抽出来的理由：这段判定的实际执行只在 Windows 上发生（`cfg(not(unix))`），在 macOS/Linux
/// 上**只有类型检查**。抽成纯布尔函数之后它可以在任何平台的测试里被穷举地跑一遍，剩下真正
/// 需要 Windows 才能验的只有"这条 Err 会不会被正确地送给用户"（见 docs/design/34 批次 2.5）。
///
/// 三分支的意图：
/// - 读到了 index ⇒ 放行（mode 有可靠来源）；
/// - 没有 index，工程里也**没有 `.git`** ⇒ 放行：forge 不要求工程是 git 仓库，这类工程本来
///   就该走"显式入口 / shebang / 0644"那一档；
/// - 没有 index，却有 `.git` ⇒ **硬失败**：这说明"本来该读到、却没读到"（git 不在 PATH、
///   index 损坏……），此时静默退化成 0644 的后果是远端几十秒后的一句 `Permission denied`。
#[cfg(any(not(unix), test))]
pub(crate) fn mode_source_must_fail_the_sync(index_loaded: bool, project_has_git_dir: bool) -> bool {
    !index_loaded && project_has_git_dir
}

/// **单一 mode 来源**：manifest / watch / changeset / full tar 都只经这里取 mode。
///
/// 返回值为 POSIX 权限位低 9 位（`& 0o777`），与 `LocalEntry::File::mode` 的口径一致。
pub(crate) fn resolve_file_mode(logical_path: &str, source_path: &Path, metadata: &std::fs::Metadata, index: &GitIndex) -> u32 {
    if let Some(IndexMode::Symlink) = index.mode_of(logical_path) {
        // 走到这里说明调用方已经确认过工作区里是一个普通文件 ⇒ 这是"符号链接被物化成普通
        // 文件"的失配。调用方本应先经 `symlink_materialized_as_file` 拦下它并明确失败；
        // 万一漏了，这里也绝不能把它当普通文件给出一个看起来很正常的 0644。
        // （真正的拦截在 `build_local_with_materialization` 里，那里能给出可操作的错误文案。）
        return 0o644;
    }
    if let Some(mode) = index.mode_of(logical_path) {
        return merge_index_and_fs_mode(mode.as_posix_mode(), metadata);
    }
    resolve_untracked_mode(logical_path, source_path, metadata)
}

/// unix：`index | 文件系统`（并集，只会加可执行位，见模块头"两个平台各自哪一份才是真值"）。
#[cfg(unix)]
fn merge_index_and_fs_mode(index_mode: u32, metadata: &std::fs::Metadata) -> u32 {
    (index_mode | (super::full_tar::unix_mode(metadata) & 0o777)) & 0o777
}

/// 非 unix：文件系统给不出权限位 ⇒ 完全以 index 为准。
#[cfg(not(unix))]
fn merge_index_and_fs_mode(index_mode: u32, _metadata: &std::fs::Metadata) -> u32 {
    index_mode & 0o777
}

/// unix：未 tracked 的文件沿用既有行为（文件系统 mode 就是真值），逐字不变。
#[cfg(unix)]
fn resolve_untracked_mode(_logical_path: &str, _source_path: &Path, metadata: &std::fs::Metadata) -> u32 {
    super::full_tar::unix_mode(metadata) & 0o777
}

/// 非 unix：没有权限位可读 ⇒ 按 §3.3 的优先级回落到"显式入口 → shebang → 0644"。
///
/// ⚠️ 这三档**只对未 tracked 的文件生效**：一旦进了 index，index 就是真值（tracked 的
/// `gradlew` 在 index 里本来就是 `100755`，不会走到这里）。
#[cfg(not(unix))]
fn resolve_untracked_mode(logical_path: &str, source_path: &Path, _metadata: &std::fs::Metadata) -> u32 {
    if is_declared_entrypoint(logical_path) || looks_like_shebang_script(source_path) {
        return 0o755;
    }
    0o644
}

/// 显式映射为可执行的构建入口（按**文件名**匹配，不看目录）。
///
/// 只列真正的入口，不列"看起来像脚本"的扩展名：把 `*.sh` 一律当可执行会把"随手放在工程里、
/// 从来不执行的数据文件"也带上可执行位，那是**猜**，而且猜错的方向是静默的（远端多一个可
/// 执行文件不会有任何提示）。带 shebang 的脚本由下一档按内容识别，比扩展名可靠。
///
/// 只被非 unix 那一档用到（unix 的文件系统 mode 本身就是真值，不需要靠名字猜）。
/// ⚠️ 仍然让它在 `test` 下也编出来：**否则这两档在任何平台上都没有运行时覆盖**
/// ——`cfg(windows)` 那半边在 macOS/Linux 上不参与编译，写错了要到真机才发现（见
/// `scripts/check-windows-client.sh` 文件头对同一件事的说明）。这里用测试补上那一半。
#[cfg(any(not(unix), test))]
fn is_declared_entrypoint(logical_path: &str) -> bool {
    let base = logical_path.rsplit('/').next().unwrap_or(logical_path);
    base == "gradlew"
}

/// 头两个字节是 `#!` ⇒ 按可执行处理（§3.3 第 3 档）。
///
/// 读不到 / 不足 2 字节 / 不是普通文件都算"不是"——这是**保守**方向：判成可执行会让远端多
/// 一个可执行位，判成不可执行则可能让脚本跑不起来。但脚本要真跑得起来本来就必须被 tracked
/// 或被显式声明，所以这里只作为最后一档兜底。
///
/// 与 `is_declared_entrypoint` 同理，在 `test` 下也编出来，让这一档真的被跑到过。
#[cfg(any(not(unix), test))]
fn looks_like_shebang_script(source_path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(source_path) else { return false };
    let mut head = [0u8; 2];
    file.read_exact(&mut head).is_ok() && &head == b"#!"
}

/// 符号链接**身份**失配：Git index 说是 `120000`（符号链接），而调用方在工作区看到的是一个
/// 普通文件。
///
/// 这就是 Windows `core.symlinks=false` 检出后的形状——那条路径上的普通文件内容**就是**链接
/// 目标字符串。此时既不能把它当普通文件上传（会在远端凭空多出一个内容为 `../foo` 的文件），
/// 也不能自行猜测该重建为什么，所以调用方必须**明确失败**（docs/design/34 §3.3）。
pub(crate) fn symlink_materialized_as_file(logical_path: &str, index: &GitIndex) -> bool {
    matches!(index.mode_of(logical_path), Some(IndexMode::Symlink))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-index-mode-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("测试需要可用的 git");
        assert!(status.success(), "git {args:?} 应该成功");
    }

    fn write(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
    }

    #[test]
    fn parses_modes_object_stage_and_path_from_nul_separated_records() {
        let raw = b"100644 1111111111111111111111111111111111111111 0\tplain.txt\0\
100755 2222222222222222222222222222222222222222 0\tscripts/build.sh\0\
120000 3333333333333333333333333333333333333333 0\tlink\0";
        let parsed = parse_index_records(raw);
        assert_eq!(parsed.get("plain.txt"), Some(&IndexMode::RegularFile));
        assert_eq!(parsed.get("scripts/build.sh"), Some(&IndexMode::ExecutableFile));
        assert_eq!(parsed.get("link"), Some(&IndexMode::Symlink));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn keeps_paths_with_spaces_and_newlines_intact() {
        let raw = b"100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 0\tdir with space/a\nb.txt\0";
        let parsed = parse_index_records(raw);
        assert!(parsed.contains_key("dir with space/a\nb.txt"), "`-z` 下的路径不该被转义或截断: {parsed:?}");
    }

    #[test]
    fn ignores_unknown_modes_and_non_utf8_paths_instead_of_guessing() {
        // 160000 = gitlink（子模块），本模块不解释；非法 UTF-8 路径跳过。两者都不该让整份 index 变空。
        let mut raw = b"160000 4444444444444444444444444444444444444444 0\tsubmodule\0".to_vec();
        raw.extend_from_slice(b"100644 5555555555555555555555555555555555555555 0\t\xff\xfe\0");
        raw.extend_from_slice(b"100644 6666666666666666666666666666666666666666 0\tkept.txt\0");
        let parsed = parse_index_records(&raw);
        assert_eq!(parsed.len(), 1);
        assert!(parsed.contains_key("kept.txt"));
    }

    #[test]
    fn non_git_directory_is_reported_as_not_a_repository_not_as_unavailable() {
        let dir = temp_dir("not-a-repo");
        let index = GitIndex::load(&dir);
        assert_eq!(index.source(), &IndexSource::NotARepository);
        assert!(!index.is_loaded());
        assert!(ensure_mode_source_trustworthy(&dir, &index).is_ok(), "非 git 工程必须放行");
    }

    #[test]
    fn reads_real_index_modes_for_plain_executable_and_symlink() {
        let dir = temp_dir("real-modes");
        git(&dir, &["init", "-q"]);
        write(&dir, "plain.txt", b"x\n");
        write(&dir, "gradlew", b"#!/bin/sh\necho hi\n");
        // 真符号链接只能在这里造（Windows 上要先有权限才行），所以这一格仍然是 unix-only。
        #[cfg(unix)]
        std::os::unix::fs::symlink("plain.txt", dir.join("link.txt")).unwrap();
        git(&dir, &["add", "-A"]);
        // 🔴 **可执行位必须用 index 手术设置，不能靠文件系统 `chmod`**（2026-09-14 QA 在
        // Windows 上实测到这条用例红）：Windows 没有 POSIX 权限位，`set_permissions(0o755)`
        // 在那边是空操作 ⇒ `git add` 记下的永远是 100644，于是"index 里的 100755 会被读成
        // 可执行"这条**恰恰是 Windows 侧唯一的 mode 来源**、最该被钉住的性质，反而只在能
        // chmod 的平台上被验过。`update-index --chmod=+x` 直接写 index 的 mode，两个平台都生效。
        git(&dir, &["update-index", "--chmod=+x", "gradlew"]);

        let index = GitIndex::load(&dir);
        assert!(index.is_loaded(), "读到了真实 index: {:?}", index.source());
        assert_eq!(index.mode_of("plain.txt"), Some(IndexMode::RegularFile));
        assert_eq!(index.mode_of("gradlew"), Some(IndexMode::ExecutableFile));
        #[cfg(unix)]
        assert_eq!(index.mode_of("link.txt"), Some(IndexMode::Symlink));
    }

    /// 🔴 **这条是本模块唯一一条直接钉住"Windows 侧 mode 来源"的用例，所以它不能是
    /// unix-only**（2026-09-14 QA 在 Windows 上跑出一条同源的 fixture 缺陷之后改成跨平台的）。
    ///
    /// 两个平台跑的是**各自的真实分支**：unix 上 index 说 100755、文件系统说 0644（模拟
    /// "checkout 之后被 chmod"）⇒ 走并集那一支；Windows 上没有 x 位可去掉 ⇒ 走"完全以 index
    /// 为准"那一支。两条分支的期望值都是 0755。
    #[test]
    fn tracked_executable_stays_executable_even_without_the_fs_bit() {
        let dir = temp_dir("tracked-exec");
        git(&dir, &["init", "-q"]);
        write(&dir, "gradlew", b"#!/bin/sh\n");
        git(&dir, &["add", "-A"]);
        // 用 index 手术置可执行位：`chmod` 在 Windows 上写不进去，那样这条用例在 Windows 上
        // 只会测到"100644 ⇒ 0644"这个**恒真**的组合（换句话说是空验收）。
        git(&dir, &["update-index", "--chmod=+x", "gradlew"]);
        // unix：把文件系统上的 x 位去掉，逼出"index 与 fs 不一致"这一格。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join("gradlew"), std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let index = GitIndex::load(&dir);
        let meta = std::fs::metadata(dir.join("gradlew")).unwrap();
        assert_eq!(
            resolve_file_mode("gradlew", &dir.join("gradlew"), &meta, &index),
            0o755,
            "index 里的可执行位不能在同步时丢掉——丢了远端就是一句 Permission denied"
        );
    }

    #[test]
    #[cfg(unix)]
    fn untracked_file_keeps_filesystem_mode_so_chmod_plus_x_without_git_add_still_works() {
        let dir = temp_dir("untracked-chmod");
        git(&dir, &["init", "-q"]);
        write(&dir, "new-script.sh", b"#!/bin/sh\n");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("new-script.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        // 刻意不 `git add`：这是"改了还没提交"的常见状态。

        let index = GitIndex::load(&dir);
        let meta = std::fs::metadata(dir.join("new-script.sh")).unwrap();
        assert_eq!(
            resolve_file_mode("new-script.sh", &dir.join("new-script.sh"), &meta, &index),
            0o755,
            "未 tracked 的文件必须沿用文件系统 mode（既有行为，零回归）"
        );
    }

    /// 纯查表那一半：不依赖本机能不能造符号链接，所以**两个平台都跑**。
    #[test]
    fn symlink_materialized_as_a_regular_file_is_recognized_from_the_index_alone() {
        let raw = b"100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 0\treal.txt\0\
120000 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb 0\tlink.txt\0";
        let index = GitIndex::from_entries(parse_index_records(raw), IndexSource::Loaded);
        assert!(symlink_materialized_as_file("link.txt", &index), "index 的 120000 就是「这是个链接」的身份");
        assert!(!symlink_materialized_as_file("real.txt", &index));
        assert!(!symlink_materialized_as_file("untracked.txt", &index), "不在 index 里 ⇒ 不判定（未 tracked 的链接由文件系统那一侧照旧处理）");
    }

    /// 真实 checkout 的形状：真造一条链接、`git add` 进 index（120000），再把它换成普通文件
    /// ——这正是 Windows `core.symlinks=false` 检出后磁盘上的样子。需要真的符号链接，故 unix-only；
    /// 上面那条查表用例负责在 Windows 上也把判定本身钉住。
    #[test]
    #[cfg(unix)]
    fn a_real_checkout_that_turned_a_symlink_into_a_regular_file_is_detected() {
        let dir = temp_dir("symlink-materialized");
        git(&dir, &["init", "-q"]);
        std::os::unix::fs::symlink("real.txt", dir.join("link.txt")).unwrap();
        write(&dir, "real.txt", b"content\n");
        git(&dir, &["add", "-A"]);

        let index = GitIndex::load(&dir);
        assert_eq!(index.mode_of("link.txt"), Some(IndexMode::Symlink), "前提：index 记的是 120000");

        // 复现 Windows `core.symlinks=false` 的检出结果：普通文件，内容是目标字符串。
        std::fs::remove_file(dir.join("link.txt")).unwrap();
        write(&dir, "link.txt", b"real.txt");

        assert!(!dir.join("link.txt").is_symlink(), "前提：这里必须真的是一个普通文件");
        assert!(
            symlink_materialized_as_file("link.txt", &index),
            "只看文件系统会把它当普通文件 ⇒ 必须由 index 的 120000 识别出这个失配"
        );
    }

    #[test]
    fn case_collision_is_reported_as_a_fact_without_assuming_the_platform() {
        let raw = b"100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 0\tFoo.txt\0\
100644 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb 0\tfoo.txt\0";
        let index = GitIndex::from_entries(parse_index_records(raw), IndexSource::Loaded);
        assert!(index.has_case_collision(), "两条只差大小写的 index 条目必须被识别出来");
        assert!(index.is_case_colliding("Foo.txt"));
        assert!(index.is_case_colliding("foo.txt"));
        assert_eq!(index.case_twin("Foo.txt"), Some("foo.txt"), "查找要给出兄弟路径本身，让调用方能报出文件名");
        assert_eq!(index.case_twin("foo.txt"), Some("Foo.txt"));
        assert_eq!(index.case_twin("FOO.TXT"), Some("Foo.txt"), "大小写与 index 不一致的写法也要能落到同一组");
        assert_eq!(index.case_twin("other.txt"), None);

        let raw_clean = b"100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 0\tFoo.txt\0";
        let clean = GitIndex::from_entries(parse_index_records(raw_clean), IndexSource::Loaded);
        assert!(!clean.has_case_collision());
        assert_eq!(clean.case_twin("Foo.txt"), None);
        assert_eq!(clean.case_twin("foo.txt"), None, "没有冲突时 case_twin 必须是不做猜测的");
    }

    #[test]
    fn same_directory_entry_follows_this_filesystems_case_sensitivity_without_assuming_the_platform() {
        let dir = temp_dir("same-entry");
        let upper = dir.join("Foo.txt");
        write(&dir, "Foo.txt", b"content\n");
        let lower = dir.join("foo.txt");
        // 直接探测本机的大小写敏感性：不敏感的文件系统上 `foo.txt` 会解析到刚写的那个文件。
        let case_sensitive = !lower.exists();

        assert_eq!(
            same_directory_entry(&upper, &lower),
            !case_sensitive,
            "判据必须如实反映本机文件系统（敏感⇒两个条目；不敏感⇒同一个条目），不能假定平台"
        );
        assert!(same_directory_entry(&upper, &upper), "同一个路径当然是同一个条目");
        assert!(!same_directory_entry(&upper, &dir.join("missing.txt")), "取不到元数据时必须落到不失败的那一侧");
    }

    /// 🔴 reviewer 2026-09-14 指出的假冲突：**两条各自独立的符号链接指向同一个目标**，
    /// 跟随软链的判据（`metadata` / `canonicalize`）会看到同一个 `dev`+`ino` ⇒ 判成"同一个
    /// 文件" ⇒ 在一次本来正常的同步上凭空造出大小写冲突失败。iOS framework 骨架
    /// （`Versions/Current/Headers`）里这种结构很常见。
    #[test]
    #[cfg(unix)]
    fn two_distinct_symlinks_to_one_target_are_not_the_same_directory_entry() {
        let dir = temp_dir("same-entry-symlinks");
        write(&dir, "target.txt", b"content\n");
        std::os::unix::fs::symlink("target.txt", dir.join("a-link")).unwrap();
        std::os::unix::fs::symlink("target.txt", dir.join("b-link")).unwrap();

        assert!(
            !same_directory_entry(&dir.join("a-link"), &dir.join("b-link")),
            "两个独立的目录项，即使指向同一个目标也不是同一个文件"
        );

        // 反证（这条断言证明上面那条确实在钉"不跟随"）：旧写法跟随软链，同一组输入给出相反答案。
        use std::os::unix::fs::MetadataExt;
        let (ma, mb) = (std::fs::metadata(dir.join("a-link")).unwrap(), std::fs::metadata(dir.join("b-link")).unwrap());
        assert_eq!(
            (ma.dev(), ma.ino()),
            (mb.dev(), mb.ino()),
            "跟随软链的实现会把这组输入判成同一个文件——所以必须用 symlink_metadata"
        );
    }

    /// 把**非 unix 那一支**也在这里跑起来（`cfg(any(not(unix), test))`）。Windows 上没有
    /// `ino`，那一支走的是"目录项探针"，它在 `cfg(windows)` 下不参与本机编译，**只有类型检查**
    /// ⇒ 用这条用例在 macOS/Linux 上把它的行为钉住。
    #[test]
    fn the_no_inode_probe_gives_the_same_answers_as_the_inode_one() {
        let dir = temp_dir("same-entry-no-inode");
        write(&dir, "Foo.txt", b"content\n");
        write(&dir, "Other.txt", b"other\n");
        let upper = dir.join("Foo.txt");
        let lower = dir.join("foo.txt");
        let case_sensitive = !lower.exists();

        assert_eq!(
            same_directory_entry_without_inode(&upper, &lower),
            !case_sensitive,
            "与带 inode 的那一支必须给出同一个答案（大小写不敏感⇒同一个条目）"
        );
        assert!(
            same_directory_entry_without_inode(&upper, &lower) == same_directory_entry(&upper, &lower),
            "两支判据在可构造的输入上不应分叉"
        );
        assert!(!same_directory_entry_without_inode(&upper, &dir.join("Other.txt")), "名字不同且不是大小写关系 ⇒ 不是同一个条目");
        assert!(!same_directory_entry_without_inode(&upper, &dir.join("missing/Other.txt")), "父目录不存在 ⇒ 不失败");
        assert!(!same_directory_entry_without_inode(&upper, &dir.join("sub/Other.txt")), "父目录不同 ⇒ 不是同一个条目");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("Foo.txt", dir.join("a-link")).unwrap();
            std::os::unix::fs::symlink("Foo.txt", dir.join("b-link")).unwrap();
            assert!(
                !same_directory_entry_without_inode(&dir.join("a-link"), &dir.join("b-link")),
                "目录项探针同样不许跟随软链——否则 Windows 上会重演同一个假冲突"
            );
        }
    }

    #[test]
    fn git_work_tree_probe_is_conservative_and_needs_no_subprocess() {
        if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_WORK_TREE").is_some() {
            // 这两个变量会让 git 去祖先链之外找仓库，捷径按设计不生效 ⇒ 下面的"不是仓库"那一半
            // 测不了。这是显式跳过并说明原因，不是让断言悄悄不跑。
            eprintln!("跳过 git_work_tree_probe：本次环境设置了 GIT_DIR/GIT_WORK_TREE");
            return;
        }
        let dir = temp_dir("worktree-probe");
        let nested = dir.join("nested/deeper");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(!may_be_inside_a_git_work_tree(&dir), "一路到根都没有 .git ⇒ 不必起 git");
        assert!(!may_be_inside_a_git_work_tree(&nested), "没有 .git 时子目录同样跳过（代价与目录深度同级，不是子进程）");

        std::fs::create_dir_all(dir.join(".git")).unwrap();
        assert!(may_be_inside_a_git_work_tree(&dir), ".git 是目录 = 普通检出");
        assert!(
            may_be_inside_a_git_work_tree(&nested),
            "祖先里有 .git ⇒ 子目录也必须走真 git：工程根可以只是仓库的一个子目录，漏判会让 Windows 上 mode 静默退化"
        );

        std::fs::remove_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git"), b"gitdir: /somewhere\n").unwrap();
        assert!(may_be_inside_a_git_work_tree(&dir), ".git 是文件 = worktree/submodule，同样要认");
    }

    /// Windows 硬失败闸门的三分支（reviewer 2026-09-14：它的端到端触发只能在 Windows 上发生，
    /// 所以至少把**判定**在任一平台上穷举钉住）。
    #[test]
    fn the_non_unix_gate_fails_only_when_a_git_dir_exists_but_the_index_was_not_read() {
        assert!(
            mode_source_must_fail_the_sync(false, true),
            "有 .git 却读不到 index ⇒ 必须硬失败，不能静默退化成 0644（远端会以 Permission denied 报出来）"
        );
        assert!(!mode_source_must_fail_the_sync(true, true), "读到了 index ⇒ 放行");
        assert!(
            !mode_source_must_fail_the_sync(false, false),
            "工程本来就不在 git 工作树里 ⇒ 合法：走「显式入口 / shebang / 0644」那一档"
        );
        assert!(!mode_source_must_fail_the_sync(true, false));
    }

    #[test]
    fn empty_index_never_reports_a_collision_or_a_mode() {
        let index = GitIndex::empty();
        assert!(!index.has_case_collision());
        assert!(!index.is_case_colliding("Foo.txt"));
        assert_eq!(index.case_twin("Foo.txt"), None);
        assert_eq!(index.mode_of("gradlew"), None);
        assert!(!index.is_loaded());
    }

    // ── 非 unix 的末档回落（§3.3 第 2/3 档）────────────────────────────────────
    // 这三条跑在 macOS/Linux 上也有意义：它们测的是"显式入口 / shebang"这个**判定函数**本身，
    // 而那正是 Windows 编译路径里唯一没有别的东西替它兜底的逻辑。没有这几条，`cfg(windows)`
    // 那半边在 CI 上只有类型检查、没有任何行为断言。

    #[test]
    fn declared_entrypoint_is_matched_by_basename_in_any_directory() {
        assert!(is_declared_entrypoint("gradlew"));
        assert!(is_declared_entrypoint("app/gradlew"), "入口在子目录里也一样要认出来");
        assert!(!is_declared_entrypoint("gradle/wrapper/gradle-wrapper.jar"));
        assert!(!is_declared_entrypoint("src/gradlew.txt"), "只按文件名精确匹配，不做前缀/后缀猜测");
        assert!(!is_declared_entrypoint("gradlew.bat"), "Windows 批处理不是远端 Linux runner 的可执行入口");
    }

    #[test]
    fn shebang_detection_reads_the_first_two_bytes_and_stays_conservative() {
        let dir = temp_dir("shebang");
        write(&dir, "script.sh", b"#!/bin/sh\necho hi\n");
        write(&dir, "data.txt", b"hello\n");
        write(&dir, "empty", b"");
        write(&dir, "one-byte", b"#");
        write(&dir, "hash-but-not-shebang", b"#comment\n");
        write(&dir, "binary", b"\x00\x01\x02#!/");

        assert!(looks_like_shebang_script(&dir.join("script.sh")));
        assert!(!looks_like_shebang_script(&dir.join("data.txt")));
        assert!(!looks_like_shebang_script(&dir.join("empty")), "不足 2 字节 ⇒ 不算，不能借 panic 当答案");
        assert!(!looks_like_shebang_script(&dir.join("one-byte")));
        assert!(!looks_like_shebang_script(&dir.join("hash-but-not-shebang")), "`#` 后面不是 `!` 就不是 shebang");
        assert!(!looks_like_shebang_script(&dir.join("binary")), "只看头两个字节，不搜全文");
        assert!(!looks_like_shebang_script(&dir.join("missing.sh")), "读不到 ⇒ 不判成可执行");
    }

    #[test]
    fn git_ls_files_command_pins_c_locale() {
        let cmd = git_ls_files_command(Path::new("/tmp/repo"));
        let envs: BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|val| val.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(envs.get("LC_ALL").and_then(|v| v.as_deref()), Some("C"));
        assert_eq!(envs.get("LANGUAGE").and_then(|v| v.as_deref()), Some("C"));
    }

    #[test]
    fn broken_git_dir_still_reports_not_a_repository_via_git_ls_files() {
        let dir = temp_dir("broken-git-dir");
        // 创建一个空的 `.git` 目录，使 `may_be_inside_a_git_work_tree` 放行并真实执行 `git ls-files`
        std::fs::create_dir_all(dir.join(".git")).unwrap();

        let output = git_ls_files_command(&dir).output().expect("测试需要可用的 git");
        assert!(!output.status.success(), "空 .git 目录不是合法仓库");
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("git_ls_files_command 空 .git 目录 stderr: {}", stderr.trim());
        assert!(
            stderr.contains("not a git repository") || stderr.contains("not a git work tree"),
            "固定 C locale 后 stderr 应为固定英文原文，实际: {stderr}"
        );

        let index = GitIndex::load(&dir);
        assert_eq!(index.source(), &IndexSource::NotARepository);
        assert!(!index.is_loaded());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_real_index_modes_with_non_ascii_filename_under_c_locale() {
        let dir = temp_dir("non-ascii-filename");
        git(&dir, &["init", "-q"]);
        write(&dir, "中文脚本.sh", b"#!/bin/sh\necho ok\n");
        git(&dir, &["add", "-A"]);
        git(&dir, &["update-index", "--chmod=+x", "中文脚本.sh"]);

        let index = GitIndex::load(&dir);
        assert!(index.is_loaded(), "应成功读取包含中文文件名的 index: {:?}", index.source());
        assert_eq!(
            index.mode_of("中文脚本.sh"),
            Some(IndexMode::ExecutableFile),
            "LC_ALL=C 下带 -z 时不应转义中文路径，且应精确读到 100755"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}