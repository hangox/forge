//! git-base 对齐之后**那一次、且只有那一次**的未提交差异计算，改用
//! `git status --porcelain=v2 -z` 直接问 git"当前工作区相对 HEAD 有什么变化"，不复用
//! mtime 版的 `sync::manifest::diff()`（team-lead 的决策）。
//!
//! **为什么这一次不能用 mtime 比对**：`sync::manifest::diff()` 的 mtime+size+mode 比对
//! 在"同一台机器、跨时间"的场景里是可靠信号（client 自己的文件系统，现在 vs 上次记录
//! 的状态——几乎所有写操作都会更新 mtime，"内容变了但 mtime 没变"需要故意伪造才会
//! 发生）。但 git-base 刚对齐完这一刻的比较，是"client 本地 mtime vs runner 刚 checkout
//! 出来的 mtime"——**两台不同机器、彼时无关的两个时钟**：`git checkout` 把文件 mtime
//! 设成"执行 checkout 那一刻"，不是提交时间，实测过（真实运行 `phase2_git_slice.rs`
//! 时，一个内容/size/mode 三者都跟 runner 对齐后状态完全一致的文件，mtime 相差 342 秒），
//! mtime 在这个特定比较里从来没有提供过真实信号。继续用它不是"多一层保险"，是在拿一个
//! 噪声当信号——去掉 mtime 之后如果只留 size+mode，一次"字节数和权限位都没变的内容
//! 修改"会被完全静默地漏掉（构建用错误的旧内容，且没有任何报错），比"效率差一点"
//! 严重得多。
//!
//! **为什么只在这一次用，不是把 mtime diff 整个换掉**：git-base 对齐之后的下一次、以及
//! 后续所有常规同步，双方重新变回"同一台机器、跨时间"的比较，mtime 又变得可靠——
//! 只在跨机器时钟这一个特定时刻不可靠，不是全面不可信。
//!
//! **`git status` 而不是 `git diff HEAD`**：后者默认不报告 untracked 文件，前者的 `?`
//! 记录类型天然覆盖"全新文件"这个 changeset 同样要处理的情况，一次调用两种都要的信息
//! 都有。
//!
//! **`--porcelain=v2 -z`，不是 v1 也不是默认输出**：v1 没有专门的 rename 记录类型
//! （score 信息缺失，且 v1 对 XY 状态位的一些组合语义不如 v2 明确）；`-z` 让路径以 NUL
//! 分隔、不做 v1 默认的 C 转义/引号包裹，带空格或特殊字符的文件名不会被转义规则搞错
//! （已经实测验证：一个叫 `"with space.txt"` 的文件在 `-z` 输出里原样出现，没有被转义
//! 或加引号）。下面的解析格式全部是实测出来的字节结构，不是照文档转述。
//!
//! **#30：被 `.gitignore` 忽略的文件也要纳入变化集合**——这是一次 deploy-runner 真实环境
//! 复测揪出的静默数据丢失修复，不是从一开始就这样设计的。`git status` 天然不报告被忽略的
//! 文件；而 forge 自己的排除契约（`.forge/config.toml` 的 `[sync] exclude`）跟 `.gitignore`
//! 是**两套完全独立的语义**——`.gitignore` 表达"不进版本库"，forge 的 `exclude` 表达"不用
//! 同步到构建机"，一个真实例子是 `local.properties`（Android SDK 路径，构建必需，但几乎
//! 总是被 `.gitignore` 忽略）。旧写法等于让 `.gitignore` 无声地叠加成了第二套排除规则，
//! 被 `.gitignore` 忽略但 forge 没有排除的文件会被完全静默漏传（没有报错、没有警告，
//! 响应看起来完全正常）。
//!
//! **踩过的坑，如实记录**：第一版实现给 `git status` 加了 `--ignored=matching`，以为跟本
//! 文件已经踩过的 `--untracked-files=all` vs `normal` 是同一类问题、同一种修法。实测发现
//! **不是**：`--ignored=matching` 只在"忽略规则匹配的是文件本身"时才会展开成逐文件记录；
//! 一旦忽略规则匹配的是**整个目录**（`.gitignore` 里写的是 `build/`，不是 `build/*.apk`
//! ——这恰恰是最常见的写法，也正是真实 bug 报告里 `/hooks/` 这条规则的形态），`git status`
//! 无论加不加 `--ignored=matching` 都只报一行目录摘要 `! build/`，不会递归展开。手动验证过
//! （`git status --porcelain=v2 --untracked-files=all --ignored=matching`，`.gitignore`
//! 写 `build/`）：输出就是 `! build/`，`build/output.apk`/`build/sub/nested.txt` 都不会
//! 单独出现——直接命中本文件已经写过的同一类"目录摘要 vs 逐文件展开"的坑，只是这次
//! `--ignored=matching` 这个选项名字看着像是为这个场景设计的，实际不是。
//!
//! **改用 `git ls-files --others --ignored --exclude-standard -z`**：`ls-files` 天然只列
//! 文件（blob），从设计上就不会有"目录摘要"这种中间态可以坍缩成——`--others` 只看未跟踪
//! 路径，`--ignored` 从"排除"反转成"只要被忽略的"，`--exclude-standard` 应用标准的
//! `.gitignore`/`.git/info/exclude`/`core.excludesFile` 三层规则（跟 `git status` 用的是
//! 同一套规则来源，只是呈现方式不同）。手动验证过：同样 `.gitignore` 写 `build/` 的场景，
//! 这条命令直接输出 `build/output.apk\0build/sub/nested.txt\0`，无论忽略规则匹配的是目录
//! 还是文件，都展开到文件级——这是两条独立命令合并结果，不是给 `git status` 加参数就能
//! 一步到位的。
//!
//! **拿到这份"连 gitignore 都不放过"的变化集合之后，谁来判断到底要不要同步**：不是
//! `git`（它的"忽略"语义从设计上就不是为这个目的服务的），是 forge 自己的 `sync.exclude`
//! globset——`diff_via_git_status` 现在多接一个 `exclude` 参数，在分类成 upsert/delete
//! **之前**先按 forge 的排除契约过滤掉不该同步的路径（`.git`/`**/build/**` 这类 forge
//! 自己也会排除的目录不会因为这次改动被重复处理出问题——它们本来就在 `sync.exclude`
//! 里，继续交给这个 globset 过滤即可）。让 forge 的排除契约成为同步范围的唯一权威判据，
//! 不再让 `.gitignore` 语义无声地叠加成第二套排除规则。
//!
//! **为什么"合并进一个集合"是错的——27787 个 VuePress 缓存文件整包重传的根因**：
//! `tracked_changes`（`git status`）和 `ignored_untracked`（`ls-files --others
//! --ignored`）虽然都曾放进同一个 `HashSet`，但它们的语义完全相反：
//! - `tracked_changes`：git **确实知道**它们相对 HEAD 变了（这是 git 自己的"增量"语义），
//!   可以无条件信 git——而且**必须**信 git（checkout 之后它们的 mtime 会变，不能用
//!   mtime 比对，见文件头）。
//! - `ignored_untracked`：git **对它们一无所知**（没被跟踪），`ls-files --others
//!   --ignored` 返回的是"当前磁盘上所有被忽略的未跟踪文件"这个**静态全集**，不是
//!   "这次有什么变化"。git 没资格替它们拍板"要不要传"——这不是 git 的管辖范围。
//!
//! 合并之后下游再也分不出谁是谁，于是第 ② 类每次都被完整重传（27838 个文件 / 665MB，
//! 与落哪台 runner 无关），比它要优化掉的非 git 路径（`sync::manifest::diff` 逐文件比对
//! mtime+size+mode，传过的不再传）更慢更笨。所以这里把它们**分开返回**，各用各的判据：
//! `tracked_changes` 无条件 upsert；其余两类拿去跟 runner 侧 manifest 逐条比对（判据与
//! `sync::manifest::diff` 完全一致），三者全同才跳过。
//!
//! 🔴 **2026-09-16 补：上面那条分界线【在同一次 `git status` 输出内部】也成立，而这一层
//! 当时漏掉了。** 上面把 `git status` 整体当成了"git 确实知道变了"的那一类，但它输出的
//! 四种记录里 `? <path>`（未跟踪）并不属于那一类——`?` 只是"磁盘上有这么个文件、它不在
//! index 里"，**不含任何相对 HEAD 的断言**（它压根不参与 HEAD 的比较）。于是未跟踪文件被
//! 归进"无条件传"那一支，症状与上面 VuePress 那次**同一形状**：同一棵未变更的树连跑两次，
//! `SyncChangeset` 的传输量逐字节相同（真机实测 `body_length=3476590` 两次）。
//! ⇒ 现在 `?` 与 `ignored_untracked` 走同一套"先与对端比对"的判据，`GitChangedPaths`
//! 相应是**三个字段**（判据两种，"未跟踪"那一侧按来源分了两格，理由见该结构体的文档）。
//! ⚠️ **这次的教训值得单独记**：犯错的形态是"**把一整条命令的语义当成同质的**"——
//! 上一次是把两条命令合并，这一次是**没去看一条命令内部的记录类型各自意味着什么**。
//! 两次都不是"漏了一类文件"，是"**把不同判据的东西放进了同一个桶**"。

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use forge_proto::generated::manifest_response::ManifestResponse;
use tokio::process::Command;

const STATUS_TIMEOUT: Duration = Duration::from_secs(30);

/// 相对 HEAD 有变化的路径集合，**按【下游判据】分成三类返回**（"合并成一个集合"是 27787
/// 个 VuePress 缓存文件整包重传的根因，见文件头）。
///
/// 判据只有两种，但**"未跟踪"那一侧有两个来源，必须分开记**：
/// - `tracked_changes`（`git status` 的 `1`/`2`/`u`）：**git 确实知道**它们相对 HEAD 变了
///   ⇒ 无条件传。
/// - `untracked`（`git status` 的 `? <path>`）：**git 对它们一无所知**（没被跟踪）
///   ⇒ 必须跟 runner 侧 manifest 逐条比对之后才决定传不传。
/// - `ignored_untracked`（`ls-files --others --ignored`）：同上，也是未跟踪 ⇒ 同一套比对。
///
/// ⚠️ **后两类判据完全相同，分开只为保住"它是从哪条命令来的"这个事实**：`ignored` 那组
/// 来自**独立的第二条命令**（`git status` 天然不报告被忽略的文件，见文件头 #30），把它并进
/// `untracked` 会让"`ls-files` 那条命令到底有没有跑"变得不可断言——本文件里正好有一条
/// 回归测试就是在验这件事（`gitignored_file_not_excluded_by_forge_...`）。
#[derive(Debug, Clone, Default)]
pub struct GitChangedPaths {
    /// `git status --porcelain=v2` 的 `1`/`2`/`u` 三种记录——git **确实知道**它们相对
    /// HEAD 变了，**无条件传**：checkout 之后它们的 mtime 会变，不能用 mtime 比对
    /// （见文件头实测的 342 秒差异）。
    pub tracked_changes: HashSet<String>,
    /// `git status --porcelain=v2` 的 `? <path>` 那一种记录——**未跟踪**（且未被
    /// `.gitignore` 忽略）。
    ///
    /// 🔴 **2026-09-16 修正**：它此前和上面那一类混在同一个集合里，于是被当成"git 确认变了"
    /// 而无条件重传。**git 对未跟踪文件恰恰一无所知**——`?` 只是"磁盘上有这个文件、它不在
    /// index 里"，不含任何"相对 HEAD 变了"的断言（它连 HEAD 都不参与比较）。⇒ 现在它和
    /// `ignored_untracked` 走同一套"先与对端比对"的判据。
    ///
    /// **代价面**：这个分类错误有两个方向。**过度发送**（每次同步重传所有未跟踪文件——
    /// 2026-09-16 真机实测：同一棵未变更的树连跑两次，`SyncChangeset body_length` 都是
    /// 3476590，逐字节相同）；**永不发送**（一个**曾经**被跟踪、本地改动后又改回原样的
    /// 文件，对 HEAD 是干净的 ⇒ 不进 `tracked_changes`；而"runner 上那份和我不一样"这件事
    /// 三个分支一个都表达不了 ⇒ runner 上留下永久坏副本，且报错指向一个本地完全正常的
    /// 文件）。两个方向同一个根因，修法也是同一个。
    pub untracked: HashSet<String>,
    /// `git ls-files --others --ignored` 的输出——**未跟踪且被 `.gitignore` 忽略**，同样是
    /// git 没资格替它们拍板的一类。判据与 `untracked` 完全相同，见上。
    pub ignored_untracked: HashSet<String>,
}

impl GitChangedPaths {
    /// **"用户自己有没有未提交改动"** —— 回答"代码干不干净"只问这一个。
    ///
    /// 判据是 **`tracked_changes` ∪ `untracked` 里存在非 forge 接入文件的路径**：
    ///
    /// ```text
    /// tracked_changes ∪ untracked（git status：改了/删了/新增但没提交、以及新增的未跟踪且【未被 gitignore】的文件）
    ///   └─ 去掉 forge 自己写进工程的接入文件（.forge/.gitignore、.forge/config.toml）
    ///        └─ 还剩东西 ⇒ true（用户真的改了代码）
    /// ```
    ///
    /// 🔴 **为什么必须【两个集合都看】（2026-09-16，合并 origin/main 时由测试逼出来的真缺陷）**：
    /// 这条方法写在 origin/main 上（本分支合并前**不存在**），当时 `? <path>`（未跟踪且未被
    /// ignore 的新文件）与 tracked 变更混在同一个 `tracked_changes` 里，所以只看它就够了。
    /// 而 ② 那次修复把 `?` 拆进了 `untracked`（理由见字段注释）⇒ **合并之后只看
    /// `tracked_changes` 会让"用户新建了一个文件"这件事彻底不被看见**，判脏变成**假阴性**
    /// （页面显示"干净"、实际有改动）——正是下面那条 🔴 警告里"比多报一次脏危险得多"的方向。
    ///
    /// ⚠️ **这条缺陷的形状值得记住（CLAUDE.md §66）**：两边各自都对——origin/main 上新写的
    /// 两条测试（`a_clean_tree_with_gitignored_artifacts_is_not_dirty` 的 ⑤、
    /// `forge_access_files_alone_do_not_count_as_user_changes` 的 ③）都是**为新语义写的**，
    /// 而 ② 的拆分也是**对的**；文本合并**干净**、编译**通过**，只有把两者放在一起跑才会红。
    /// **本分支单独测不出来**（这个方法当时不存在），**origin/main 单独也测不出来**（`?` 还在
    /// 老桶里）——是"推前跑一遍 workspace 测试"这一步把它拦下的。
    /// 守卫：上面那两条测试的 ③/④/⑤ 三处断言，**任何一处把 `untracked` 从这条链里去掉都会红**。
    ///
    /// 🔴 **为什么要摘掉那两个文件，而不是"集合非空就算脏"**
    /// （2026-09-16 team-lead 拍板的方案 B；口径是"回答用户的问题"而不是"git status 字面是否为空"）：
    /// `.forge/.gitignore` 是 forge 自己在首次运行时落下的，**用户一个字节都没碰**，却又没有
    /// 任何提示告诉他为什么脏、怎么消除 ⇒ 每个新工程、用户第一次用之前就恒报"有未提交改动"，
    /// 用户很快会不再信这个信号（"狼来了"），字段彻底失去排查价值。
    ///
    /// 摘掉哪些**不是这里手写的名单**：判据委托给
    /// [`crate::config::project::is_forge_access_path`]，它以 `FORGE_GITIGNORE_CONTENT` 的
    /// 白名单为单一真相源（白名单放行哪两条，这里就摘哪两条）。
    ///
    /// ⚠️ **已知取舍：这条口径漏报一种情况，是刻意接受的**（2026-09-16 team-lead 裁决时明写）——
    /// 用户**已经提交过** `.forge/config.toml`，之后又改了它（比如换 `manager_url`）却没再提交：
    /// 这里会报"干净"。**为什么不收窄成"已跟踪的变更不做排除"**（那样就能抓到这一格）：
    /// **因为 `.forge/.gitignore` 会被 forge 自己重写**——`ensure_forge_gitignore` 会把旧黑名单
    /// 形态自动迁移成白名单形态（真机实测：`git status` 出现一条 tracked 的 `M`），收窄之后
    /// **每次 forge 升级都会让所有老用户同时被误报一次"脏"**。用一个高频假阳性（影响全员）
    /// 换掉一个低频假阴性（只有主动改接入配置又不提交的人会撞上），这笔账是这么算的。
    /// 守卫：`tests::forge_rewriting_a_committed_gitignore_does_not_make_the_tree_dirty`
    /// ——**改回"只排除未跟踪"必须先看它红不红**。
    /// 🔴 而且它判的是**具体的那两个路径**，不是"某种形状"——`.startsWith('.')` 或
    /// "跳过整个 `.forge/`"都会把用户真实的 `.env` / `.forge/notes.txt` 改动一起藏起来，
    /// 那是假阴性（页面显示干净、实际有改动），比多报一次脏危险得多。qa 已按 §㊸ 给这两类
    /// 各补了一条反向守卫。
    ///
    /// 🔴 **为什么不是 `is_empty()`**（2026-09-16 qa 真机实测暴露的缺陷，改这一处的全部理由）：
    /// `is_empty()` 还多看一个 `ignored_untracked`，而那里面必然有 **forge 自己写的、天然被
    /// `.gitignore` 挡住的文件**（`.forge/logs/job_*.log`、`.forge/state/builds.json`；真实
    /// 工程还会有 `build/`、`node_modules/`、`local.properties`…）。后果是**判脏几乎恒真**：
    ///
    /// ```text
    /// qa 真机四档对照（真 CLI 提交 → 读 manager 库里的 client_git_dirty）
    ///   干净树·首次跑                       → 1
    ///   干净树·第二次跑                     → 1
    ///   干净树 + .forge/.gitignore 已提交   → 1   ← 提交那个 gitignore 也救不了
    ///   真有未提交改动                      → 1   ← 跟上面三档同值，区分不出来
    ///   非 git 目录                         → NULL（只有这一档是对的）
    /// ```
    ///
    /// ⇒ 这个字段存在的**唯一**意义就是让用户区分"我是干净的"和"我真有改动"，恒真等于它
    /// 一个字都没说。
    ///
    /// ⚠️ **这不是"被忽略的文件不该同步"**（那是文件头 #30 那次真实数据丢失修复，两者无关）：
    /// 同步该不该带 `ignored_untracked` 由 `diff_via_git_status` 逐条比对决定，跟"代码干不干净"
    /// 是两个不同的问题。**一个集合服务两个问题，就是这次缺陷的形状**——所以这里给两个方法、
    /// 让调用方必须显式选一个。
    pub fn has_uncommitted_changes(&self) -> bool {
        // 两个集合都要看——`?`（未跟踪且未被 ignore 的新文件）在 `untracked` 里，见上面那条
        // 🔴 注释。`ignored_untracked` 仍然**不**参与：它里面必然躺着 forge 自己的 logs/state
        // 与工程的 build/ 产物，看它会让判脏恒真。
        self.tracked_changes
            .iter()
            .chain(self.untracked.iter())
            .any(|path| !crate::config::project::is_forge_access_path(path))
    }

    /// 两个集合都空 ⇒ 这次同步**没有任何要处理的路径**。
    ///
    /// ⛔ **不要用它回答"本地代码干不干净"**——那要问 [`Self::has_uncommitted_changes`]。
    /// 上面那段 qa 实测就是误用的后果（ignored 集合里永远躺着 forge 自己写的日志/state 文件）。
    /// 这个方法保留，是因为"同步有没有东西要处理"确实还成立着；但它**不回答**那个用户问题。
    pub fn is_empty(&self) -> bool {
        self.tracked_changes.is_empty() && self.untracked.is_empty() && self.ignored_untracked.is_empty()
    }
}

/// 计算"相对 HEAD 的未提交差异"，三类分开返回（见 `GitChangedPaths`）。
///
/// **rename 不需要特殊处理**：一次干净的 rename 会让旧路径和新路径都进 `tracked_changes`
/// ——旧路径此刻磁盘上已经不存在（`LocalManifest` 里查不到，判成 delete），新路径磁盘上
/// 存在（判成 upsert），效果自然等价于"删旧建新"，不用单独写一条"这是 rename，所以
/// 怎样怎样"的分支——这也是 team-lead 要求"想清楚 rename 那行怎么处理"的答案：不是
/// 想清楚怎么特殊处理它，是想清楚为什么不需要特殊处理它。
pub async fn changed_paths_since_head(repo_dir: &Path) -> Result<GitChangedPaths> {
    let raw = run_git_status_raw(repo_dir).await?;
    let parsed = parse_porcelain_v2_z(&raw)?;
    // #30：`git status` 本身天然不报告被 `.gitignore` 忽略的路径，这是独立的第二条命令
    // ——见本文件头 #30 一节为什么不是给 `git status` 加个参数就够了。
    let ignored_untracked = list_ignored_untracked_files(repo_dir).await.context("列出被 .gitignore 忽略的未跟踪文件失败")?;
    Ok(GitChangedPaths { tracked_changes: parsed.tracked, untracked: parsed.untracked, ignored_untracked })
}

/// 仅判定本地是否相对 HEAD 存在未提交改动（等同于 `changed_paths_since_head(..).has_uncommitted_changes()`），
/// 但跳过全盘 `git ls-files --ignored` 子进程——因为 `has_uncommitted_changes` 从不消费 `ignored_untracked`。
pub async fn has_uncommitted_changes_since_head(repo_dir: &Path) -> Result<bool> {
    let raw = run_git_status_raw(repo_dir).await?;
    let parsed = parse_porcelain_v2_z(&raw)?;
    Ok(GitChangedPaths {
        tracked_changes: parsed.tracked,
        untracked: parsed.untracked,
        ignored_untracked: HashSet::new(),
    }
    .has_uncommitted_changes())
}

async fn run_git_status_raw(repo_dir: &Path) -> Result<Vec<u8>> {
    // 不复用 `git.rs::run_git_in`（要求输出是合法 UTF-8 才能返回 `String`）——`-z` 输出的
    // 路径理论上可能包含非 UTF-8 字节（本地文件系统允许非 UTF-8 文件名的极端情况），这里
    // 直接拿原始字节，把"路径是不是合法 UTF-8"这个判断留给上层（`String::from_utf8_lossy`
    // 在真的撞上非法字节时会替换成 U+FFFD 而不是让整次同步直接失败——这类文件本来就不该
    // 出现在正常同步范围内，但"忽略/替换"和"整个调用报错崩溃"是两种不同严重程度，这里
    // 选前者）。
    let mut command = Command::new("git");
    command.arg("-C").arg(repo_dir).args(["status", "--porcelain=v2", "-z", "--untracked-files=all"]);
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).stdin(std::process::Stdio::null()).kill_on_drop(true);
    let child = command.spawn().context("启动 git status 子进程失败")?;
    let output = tokio::time::timeout(STATUS_TIMEOUT, child.wait_with_output()).await.context("git status 超时")?.context("等待 git status 子进程失败")?;
    if !output.status.success() {
        return Err(anyhow!("git status 失败（退出码 {:?}）: {}", output.status.code(), String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(output.stdout)
}

/// #30：`git ls-files --others --ignored --exclude-standard -z`——被 `.gitignore` 忽略、
/// 且未被 git 跟踪的文件，逐文件列出（不会像 `git status --ignored` 那样对整个被忽略的
/// 目录坍缩成一行摘要，见本文件头 #30 一节）。输出格式比 porcelain v2 简单得多：纯路径、
/// NUL 分隔，没有状态位前缀（`ls-files` 本来就不是"哪儿变了"的语义，是"哪些文件存在"）。
async fn list_ignored_untracked_files(repo_dir: &Path) -> Result<HashSet<String>> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo_dir).args(["ls-files", "--others", "--ignored", "--exclude-standard", "-z"]);
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).stdin(std::process::Stdio::null()).kill_on_drop(true);
    let child = command.spawn().context("启动 git ls-files 子进程失败")?;
    let output = tokio::time::timeout(STATUS_TIMEOUT, child.wait_with_output()).await.context("git ls-files 超时")?.context("等待 git ls-files 子进程失败")?;
    if !output.status.success() {
        return Err(anyhow!("git ls-files 失败（退出码 {:?}）: {}", output.status.code(), String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(output.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()).map(|r| String::from_utf8_lossy(r).into_owned()).collect())
}

/// 解析 `git status --porcelain=v2 -z` 的原始字节输出。**实测出的精确记录格式**（用真实
/// git 仓库 + `xxd` 逐字节核对过，不是转述文档）：
///
/// - 普通变更：`1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`——**7 个**空格分隔的定长
///   字段（XY/sub/mH/mI/mW/hH/hI）之后是 path。
/// - rename/copy：`2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <score> <path>`——**8 个**定长
///   字段之后是 path，**紧跟着一条独立的 NUL 分隔记录，内容是 origPath**（不是同一条
///   记录内用空格分隔的字段——这是最容易写错的一处，origPath 是"下一条记录"，不是
///   "这条记录的下一个字段"）。
/// - untracked：`? <path>`。
/// - unmerged（冲突）：`u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>`——**9 个**
///   定长字段之后是 path。这批不做冲突的特殊处理（没有自动合并策略），冲突路径按"有
///   变化"对待，会不会被正确同步取决于此刻磁盘上的实际内容，跟普通变更走同一条路径。
/// - ignored：`! <path>`——只有显式传 `--ignored` 才会出现，这里没传（#30 改用独立的
///   `git ls-files --others --ignored --exclude-standard` 覆盖被忽略文件这个场景，见本
///   文件头 #30 一节为什么不是给 `git status` 加参数），理论上不会走到，如实忽略而不是
///   报错，万一未来 git 行为变化也不至于让整次同步崩掉。
///
/// `parse_porcelain_v2_z` 的产出——**按"git 是不是真的知道这个路径变了"分开**。
///
/// 这条分界线是本文件的核心（见 `GitChangedPaths`），而它恰好落在**同一份 `git status`
/// 输出内部**：`1`/`2`/`u` 是"相对 HEAD 的差异"（git 自己的增量语义，可以无条件信），
/// `?` 只是"磁盘上有个未跟踪文件"（不含任何相对 HEAD 的断言——它压根不参与 HEAD 的比较）。
#[derive(Debug, Default)]
struct PorcelainV2Paths {
    /// `1`/`2`/`u` 三种记录：git 确认它们相对 HEAD 变了。
    tracked: HashSet<String>,
    /// `? <path>`：未跟踪，git 不掌握它的内容归属。
    untracked: HashSet<String>,
}

fn parse_porcelain_v2_z(raw: &[u8]) -> Result<PorcelainV2Paths> {
    let mut out = PorcelainV2Paths::default();
    let mut records = raw.split(|&b| b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let text = String::from_utf8_lossy(record).into_owned();
        if let Some(rest) = text.strip_prefix("? ") {
            // 🔴 未跟踪 ⇒ **不是**"git 知道它变了"（见 `PorcelainV2Paths` 文档）。
            // 这里曾经是 `paths.insert(...)`，和下面三种记录进同一个集合，于是下游把它当
            // "git 确认变了"无条件重传——2026-09-16 修正，见 `GitChangedPaths::untracked`。
            out.untracked.insert(rest.to_string());
        } else if let Some(rest) = text.strip_prefix("1 ") {
            out.tracked.insert(nth_field_onward(rest, 7).context("解析 git status 普通变更记录失败")?);
        } else if let Some(rest) = text.strip_prefix("2 ") {
            out.tracked.insert(nth_field_onward(rest, 8).context("解析 git status rename 记录失败")?);
            // origPath 是紧跟着的下一条独立 NUL 记录，不是本记录内的字段——见函数文档。
            let orig = records.next().context("git status rename 记录缺少紧跟的 origPath 记录")?;
            out.tracked.insert(String::from_utf8_lossy(orig).into_owned());
        } else if let Some(rest) = text.strip_prefix("u ") {
            out.tracked.insert(nth_field_onward(rest, 9).context("解析 git status 冲突记录失败")?);
        } else if text.starts_with('!') {
            // 只有传 --ignored 才会出现，这里没传该参数（#30 改用独立的 `git ls-files`
            // 覆盖这个场景），理论上不会走到——如实忽略而不是报错，万一未来 git 行为变化
            // 也不至于让整次同步崩掉。
        } else {
            return Err(anyhow!("git status --porcelain=v2 输出了未识别的记录类型: {text:?}"));
        }
    }
    Ok(out)
}

/// `rest` 是去掉记录类型前缀（"1 "/"2 "/"u "）之后的剩余文本，`skip` 是到 path 之前还有
/// 几个空格分隔的定长字段。**必须按"跳过恰好 `skip` 个字段，剩余全部当 path"来切**，
/// 不能对整个字符串调 `split_whitespace`/`split(' ')` 取最后一段——path 本身可能含空格
/// （实测过：`"with space.txt"` 这类文件名在 `-z` 输出里原样出现，按空格切会把它切碎）。
fn nth_field_onward(rest: &str, skip: usize) -> Result<String> {
    let mut idx = 0;
    for _ in 0..skip {
        let space = rest[idx..].find(' ').context("git status 记录字段数量少于预期")?;
        idx += space + 1;
    }
    Ok(rest[idx..].to_string())
}

/// "git 对它们一无所知"那一类的判据——**`untracked` 与 `ignored_untracked` 共用**：逐条跟
/// runner 侧 manifest 比 `mode + mtime_ms + size`（与 `sync::manifest::diff` 共用
/// `entry_matches`，判据完全一致），三者全同才跳过。
///
/// **为什么这两类能共用、而 `tracked_changes` 不能**：后者 git 明确知道它相对 HEAD 变了，
/// 而且 **checkout 之后 git 会把它的 mtime 改掉**（文件头实测过 342 秒的差异）⇒ 拿 mtime
/// 比它必然比不过，只能无条件传。**未跟踪文件不参与 checkout**（git 根本不动它们），runner
/// 侧那份是 changeset 应用时按 client 发来的 `mtime_ms` **显式 `set_mtime`** 落盘的
/// （`forge-runner/src/sync/changeset.rs`）⇒ 只要文件没再被改过，这三个值两边就是同一份。
///
/// 🔴 **这个前提的承载面在 runner 侧，改那边时要回来重新确认**：一旦 runner 不再回写 client
/// 的 mtime，"未改动的未跟踪文件"就会每次都被判成不一致 ⇒ 退回"每次重传"——**症状与本次要
/// 修的一模一样，只是换了成因**。所以这条不是就近推导，是一个跨端约定。
///
/// ⚠️ **诚实边界（2026-09-16 收口）：这个前提现在是【有测试钉住的跨端约定】，不再是"只有约定"。**
/// 它的依据原本只有 runner 侧相邻的两行（`set_mtime(&dst, *mtime_ms)` 与随后写 manifest 的
/// `Entry::File { mtime_ms: *mtime_ms as i64, .. }`，`forge-runner/src/sync/changeset.rs`），
/// **当时没有任何测试钉住它**——于是补了
/// `crates/forge-runner/src/sync/changeset.rs` 的 `mod mtime_premise_tests`
/// （用例 `applied_changeset_records_the_clients_mtime_ms_verbatim_and_survives_a_manifest_rebuild`）。
/// 那条测试走**完整真实链路**（真文件 → client 真 `build_local_with_materialization` +
/// 真 `changeset::build` → runner 真 `apply_blocking`），三条断言分别盯：
/// ① manifest 里记的 `mtime_ms` == client 发来的那个值；② 落盘 mtime 也保留毫秒；
/// ③ `rebuild_from_disk`（rules hash 变化时的那条路）重建出来的仍与 ① 一致。
/// 四条 mutation 各自只打红目标断言（M1→①，M2/M3→②，M4 打在 `manifest.rs` 的读盘换算上→③），
/// **其中 M2「照抄值进 manifest 但根本不调 `set_mtime`」只被 ②/③ 抓住、① 是绿的**——这正是
/// 只断言 ① 不够的理由，也是它此前最容易漏过的那个形态。
///
/// 🔴 **本文件下面那条 `untracked_file_matching_remote_is_not_re_sent` 仍然抓不到上面这些**
/// （它**手工构造**两边账本，runner 侧行为一变照样绿，§107 假绿家族：验证的是"判据的接线"，
/// 不是"对端真的回写了 mtime"）——两条测试是**互补**的，不是重复：那条管本文件这段判据的
/// 接线，runner 那条管对端的前提。
/// ⇒ **真机两连跑（第二次 `SyncChangeset` 传输量应显著下降）仍然是唯一的端到端证据**，
/// 测试只把"对端破坏了约定"从静默变成了会响。
fn classify_git_ignorant(
    paths: &HashSet<String>,
    local: &crate::sync::manifest::LocalManifest,
    remote_entries: &BTreeMap<&str, &forge_proto::generated::manifest_response::ManifestResponseEntriesItem>,
    exclude: &globset::GlobSet,
    upserts: &mut Vec<String>,
    deletes: &mut HashSet<String>,
) {
    for path in paths {
        if exclude.is_match(path) {
            continue;
        }
        // 本地磁盘上没有它（`local` 是"磁盘上现在是什么"的权威来源）⇒ 用户删了它。
        let Some(entry) = local.entries.get(path) else {
            deletes.insert(path.clone());
            continue;
        };
        let remote_matches = remote_entries
            .get(path.as_str())
            .map(|remote_entry| crate::sync::manifest::entry_matches(remote_entry, entry))
            .unwrap_or(false);
        if !remote_matches {
            upserts.push(path.clone());
        }
    }
}

/// `changed_paths_since_head` 给出三类路径，这里用 `LocalManifest`（"磁盘上现在是什么"
/// 的权威来源）把它转成 `sync::manifest::ManifestDiff` 同一个形状——下游（changeset 构造）
/// 不需要关心这份 diff 到底是 mtime 版算出来的还是 git status 版算出来的，两者产出同一个
/// 类型。
///
/// **三类，判据只有两种（本次修复的核心）**：
/// - `tracked_changes`：git 确实知道它们变了，**无条件** upsert（checkout 后它们的 mtime
///   会变，不能拿 mtime 比对，见文件头）。
/// - `untracked` / `ignored_untracked`：git 对它们一无所知，**跟 `remote` 逐条比对
///   mtime/size/mode**（判据与 `sync::manifest::diff` 完全一致，共用 `entry_matches`），
///   三者全同才跳过。两类共用一个 `classify_git_ignorant`。
///
/// **`remote` 是必需参数（本轮修复）**：`Option` 在类型层面允许了"我不知道远端是什么"，
/// 而"从未被 git 跟踪、又已被删除"的文件唯一能被发现的途径就是拿 remote 账本跟本地比对
/// ——remote 为 None 时这一类删除永远漏掉（见文件尾 `deleted_never_tracked_...` 那条
/// 回归测试）。`remote` 字段在 `ManifestResponse` 里、拉一次 HTTP 的成本（WalkDir 全量
/// 扫描那份大钱已经花了）远小于一类静默缺陷，所以这里**总是**要有 remote。
///
/// **`exclude` 参数（#30）**：三类路径现在都可能包含被 `.gitignore` 忽略、但 forge
/// `sync.exclude` 没有排除的路径（这正是这次要修的场景），也可能反过来包含 forge
/// `sync.exclude` 排除、但没被 `.gitignore` 忽略的路径（比如用户在 `.forge/config.toml`
/// 里额外加的排除规则，`.gitignore` 并不知道）。这两种情况都必须在分类成 upsert/delete
/// **之前**过滤掉——一个 forge 排除的路径不该出现在这份 diff 里，不管 git 怎么看待它；
/// `local`（`LocalManifest`）本身在构建时也是用同一个 `exclude` 过滤过的（见
/// `sync::manifest::build_local`），如果这里不提前过滤，一个被排除的路径会因为
/// "不在 `local.entries` 里"而被误判成 delete——这不是它真的被删除了，是它从来就不在
/// 同步范围内，这两种语义不能混淆。
/// 【生产漏传缺陷止血方案第③层，2026-09-08，git 路径的第二道守卫】调用方（`sync_now`）
/// 在拿到 `changed` 之后、调 `diff_via_git_status` **之前**应该先过一遍这个检查——
/// 即使目录 Create 根本没有被 notify 看见（比如 watcher 因为目录数超限而降级、或者
/// 补注册这条链路完全没触发过），git 路径仍然可能独立发现同一类漏传：
/// `changed_paths_since_head` 报告了一个路径变化，磁盘上这个文件真的存在，但
/// `local`（watcher 缓存的 manifest）完全不知道它。
///
/// **只返回 `bool`，不返回具体路径列表**——调用方拿到 `true` 后应该做的是"重新拿一份
/// fresh `LocalManifest`，再重新跑一遍 `diff_via_git_status`"，而不是"把这些路径单独
/// 塞进 upsert"：`build_changeset` 依赖完整的 `LocalManifest` 条目（size/mode/mtime），
/// 只在 diff 这一层把路径名塞进 upsert 会制造"upsert 名字在、元数据缺"的下一类错误
/// （方案明确否掉的简化写法）。
pub fn changed_existing_path_missing_from_local(
    project_root: &Path,
    local: &crate::sync::manifest::LocalManifest,
    changed: &GitChangedPaths,
    exclude: &globset::GlobSet,
) -> bool {
    changed
        .tracked_changes
        .iter()
        .chain(changed.untracked.iter())
        .chain(changed.ignored_untracked.iter())
        .filter(|path| !exclude.is_match(path.as_str()))
        .any(|path| !local.entries.contains_key(path.as_str()) && project_root.join(path).symlink_metadata().is_ok())
}

pub fn diff_via_git_status(
    project_root: &Path,
    local: &crate::sync::manifest::LocalManifest,
    changed: &GitChangedPaths,
    remote: &ManifestResponse,
    exclude: &globset::GlobSet,
) -> crate::sync::manifest::ManifestDiff {
    let mut upserts = Vec::new();
    let mut deletes: HashSet<String> = HashSet::new();

    // `tracked_changes`：git 确实知道它们变了，无条件信 git——"在本地就 upsert、不在就
    // delete"（同一个路径从磁盘上消失 = 用户删了一个跟踪文件）。
    for path in &changed.tracked_changes {
        if exclude.is_match(path) {
            continue;
        }
        if local.entries.contains_key(path) {
            upserts.push(path.clone());
        } else {
            deletes.insert(path.clone());
        }
    }

    // **git 对它们一无所知的那两类**（`untracked`、`ignored_untracked`）：跟 remote 逐条
    // 比对。两类判据完全相同，共用一个函数（§67：别为同一个动作写第二种形态）。
    //
    // 先把 remote 条目收成一张 BTreeMap 索引（避免每个文件都线性扫一遍整份 manifest——
    // 27787 个文件乘 N 就是 O(n²)）。
    let remote_entries: BTreeMap<&str, &forge_proto::generated::manifest_response::ManifestResponseEntriesItem> =
        remote.entries.iter().map(|e| (crate::sync::manifest::remote_entry_path(e), e)).collect();
    classify_git_ignorant(&changed.untracked, local, &remote_entries, exclude, &mut upserts, &mut deletes);
    classify_git_ignorant(&changed.ignored_untracked, local, &remote_entries, exclude, &mut upserts, &mut deletes);

    // 对称循环（本轮修复，方向与 `sync::manifest::diff` 一致）：遍历 remote 的 key，
    // 本地没有的进 deletes。"从未被 git 跟踪、又已被删除"的文件 git 完全看不见——不在
    // `tracked_changes`（从未 add）、也不在 `untracked` / `ignored_untracked`（磁盘上已不
    // 存在），只有
    // 靠 remote 账本才能发现它该被删掉。deletes 用 HashSet：tracked_changes 那条可能
    // 已经为同一个被跟踪文件的删除加过它，去重交给集合天然完成。
    for entry in &remote.entries {
        let path = crate::sync::manifest::remote_entry_path(entry);
        if exclude.is_match(path) {
            continue;
        }
        if !local.entries.contains_key(path) {
            deletes.insert(path.to_string());
        }
    }

    // ── 统一守卫：`deletes` 里绝不允许出现一个磁盘上仍然存在的文件 ──────────────────
    //
    // 【为什么这道守卫必须存在，而且必须放在这里（后果层），不是放进上面某个循环（成因层）】
    //
    // 上面三处都用同一个判据往 `deletes` 里塞东西（`tracked_changes` 那条循环，加上
    // `classify_git_ignorant` 被调用的那两次）：「这个路径不在 `local.entries` 里」。
    // 而 **`local.entries` 里没有 ≠ 磁盘上没有**。已知会让两者背离的成因至少三个：
    //
    //   ① forge `sync.exclude` 排除了它  → 它从来就不在同步范围内，不是被删了
    //      （这一条上面各循环开头的 `exclude.is_match` 已经拦住了）
    //   ② `local` 是陈旧快照            → daemon 的 watcher manifest 按**建立时**的 exclude
    //      维护、或漏了 OS 事件；文件在磁盘上好好的，账本里没有
    //   ③ case-only rename              → macOS 默认 APFS 大小写不敏感、git `core.ignorecase`
    //      默认 true ⇒ `Foo.kt` 改成 `foo.kt` 时 `git status` **完全无输出**；
    //      `local.entries` 是 `BTreeMap<String,_>`（大小写敏感）里存的是磁盘名 `foo.kt`，
    //      而 remote（Linux，大小写敏感）里是 `Foo.kt` ⇒ `contains_key("Foo.kt")` 为 false
    //
    // ②③ 都不是删除。删下去的后果**不是"多传一次"，是远端文件净丢失**——尤其 ③：
    // 远端的 `Foo.kt` 被删，而 `foo.kt` 三个集合都不在——`tracked_changes` 里没有（git
    // 看不见这次改名）、`untracked` / `ignored_untracked` 里也没有（它是 tracked 文件）
    // ⇒ 永远不会被 upsert ⇒ 文件从远端彻底消失，而 client 报「同步成功」。
    //
    // 🔴 **这个洞察在本仓库已经被写过两遍**（本函数文档里 exclude 那段、
    // `daemon/server.rs` 里"陈旧快照会被误判成 delete"那条测试注释），两次都只堵了自己
    // 碰到的那一个成因，然后第三个成因（case-rename）在 2026-09-01 冒出来。
    // ⇒ 所以这次不再堵第三个成因，改为**检验后果**：把 `deletes` 交出去之前，逐条确认
    // 那个文件真的已经从磁盘上消失了。将来出现第 ④ 个成因时，这道守卫照样拦得住。
    //
    // 【成本】`deletes` 通常是个位数，每条一次 `symlink_metadata`（用 symlink 版：
    // 断掉的符号链接本身也算"还存在"，不该被当成删除）。
    let mut suppressed_still_on_disk: Vec<String> = Vec::new();
    deletes.retain(|path| {
        if project_root.join(path).symlink_metadata().is_ok() {
            suppressed_still_on_disk.push(path.clone());
            false
        } else {
            true
        }
    });

    // 守卫拦下一条 delete 之后还欠一半：**新名字得传上去**。
    // case-only rename 场景里，被拦下的是 remote 的旧名 `Foo.kt`，而磁盘上的真实名字
    // `foo.kt` 此刻三个集合都不在——`tracked_changes` / `untracked` / `ignored_untracked`
    // 都没有它，只在 `local.entries`
    // 里。只补这一种情况（大小写不同的同名条目），**不做全面双向 diff**：那会把 git 路径
    // 退化成 manifest 全量比对，丢掉 git 增量这条路存在的全部理由。
    for suppressed in &suppressed_still_on_disk {
        // 账本里本来就有这个 key 的话，它压根不该走到 deletes（防御性分支）
        if local.entries.contains_key(suppressed.as_str()) {
            continue;
        }
        let actual = local
            .entries
            .keys()
            .find(|k| k.eq_ignore_ascii_case(suppressed) && k.as_str() != suppressed.as_str());
        if let Some(actual) = actual
            && !exclude.is_match(actual)
            && !upserts.iter().any(|u| u == actual)
        {
            upserts.push(actual.clone());
        }
    }

    upserts.sort();
    let mut deletes: Vec<String> = deletes.into_iter().collect();
    deletes.sort();
    crate::sync::manifest::ManifestDiff { upserts, deletes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-gitstatus-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = StdCommand::new("git").arg("-C").arg(dir).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").status().unwrap();
        assert!(status.success(), "git {args:?} 应该成功");
    }

    /// 大多数既有测试不关心 forge 排除契约（测的是 git status 解析本身），给它们一个
    /// 什么都不匹配的空 globset，避免每条测试都重复写一遍 `GlobSetBuilder` 样板。
    fn empty_exclude() -> globset::GlobSet {
        globset::GlobSetBuilder::new().build().expect("空 GlobSetBuilder 构建不应失败")
    }

    /// "git 报出来的用户改动"有**两种**桶——`tracked_changes`（已跟踪文件的 A/M/D）与
    /// `untracked`（`?` 记录，新增且未被 ignore 的文件）；2026-09-16 的 ② 修复把 `?` 从前者
    /// 拆进了后者（理由见 `GitChangedPaths` 字段注释）。
    ///
    /// **正对照只关心"git 真的报了这个路径"，不关心它落在哪个桶**——所以用这一个判据，
    /// 不要把断言写死在某个桶名上：写死过一次，一拆桶就红——**两处都在
    /// `forge_access_files_alone_do_not_count_as_user_changes` 里**（① 与 ④ 两个正对照），
    /// 而它们要测的并不是分桶。
    /// ⚠️ **别把上面这句读成"两个测试各一处"**：`a_clean_tree_with_gitignored_artifacts_*`
    /// 那次**也红了**，但它红在 **⑤**（"新增未跟踪的文件也算未提交改动"那条，走的是
    /// `has_uncommitted_changes()`，机制不同），它里面**根本没有桶名写死的断言**，
    /// 本 helper 也没有用在那里。
    /// ⚠️ **反向发现（reviewer §㊱ 复核时实测，值得留着）**：helper 化之前，① 是**先 panic**
    /// 的那一条 ⇒ 它**后面**那条 ③（真正的判脏守卫：用户自己的点文件必须判脏）**从来没被
    /// 执行过**。helper 化之后这些断言才第一次真正跑通——即"把正对照的判据放宽"顺带让
    /// 一条从未运行过的守卫复活了。改动这里时记住这个顺序依赖：**正对照先炸会掩盖它后面
    /// 所有的断言**（§47 的注意力掩盖），而输出上只看得到"这条测试红了"。
    /// ⚠️ 反过来，**专门测分桶**的断言（如 `untracked_file_matching_remote_is_not_re_sent`）
    /// 仍应直接指名桶，不要用这个 helper——那会把"落在哪个桶"这个被断言的性质抹掉。
    fn git_reports_change(changed: &GitChangedPaths, path: &str) -> bool {
        changed.tracked_changes.contains(path) || changed.untracked.contains(path)
    }

    /// 一个保证不存在的 project_root。
    ///
    /// 下面绝大多数用例测的是**分类逻辑**（一个路径该进 upsert 还是 delete），它们只在
    /// 内存里造 `LocalManifest`/`ManifestResponse`，磁盘上什么都没有。传一个不存在的根，
    /// 让「磁盘上还在吗」这道守卫对它们恒为 false ⇒ 保持这些用例原有的语义不变。
    ///
    /// ⚠️ **这也意味着这些用例完全没有覆盖那道守卫**——守卫本身由
    /// `deletes_never_contain_a_file_that_still_exists_on_disk` 和
    /// `case_only_rename_...` 两条专门的用例覆盖，它们会真的在 tempdir 里建文件。
    /// 不要因为"status 这一批全绿"就以为守卫被测到了。
    fn no_disk_root() -> std::path::PathBuf {
        std::path::PathBuf::from("/forge-test-nonexistent-root-do-not-create")
    }

    /// 构造一个只有 `tracked_changes` 的 `GitChangedPaths`——大多数测试只关心 `git status`
    /// 里 `1`/`2`/`u` 那三种记录（"git 确实知道它变了"）的解析本身。
    ///
    /// ⚠️ 用它来断言"某个未跟踪文件应该被传"是**错的**：未跟踪的文件走的是 `untracked`
    /// 那一格，用这个 helper 会把未跟踪文件塞进"无条件传"那一支——那正是 2026-09-16 修掉
    /// 的分类错误本身。测未跟踪文件请走**真实路径**（`changed_paths_since_head` + 断言
    /// `changed.untracked`），不要在这里手工拼一个集合——那样测的是"我拼的东西长什么样"，
    /// 不是"解析器把 `?` 放到了哪一格"。`untracked_file_matching_remote_is_not_re_sent`
    /// 走的就是真实路径。
    fn tracked(changed: HashSet<String>) -> GitChangedPaths {
        GitChangedPaths { tracked_changes: changed, untracked: HashSet::new(), ignored_untracked: HashSet::new() }
    }

    /// 构造一份 `ManifestResponse`，供 ignored-untracked 跟 remote 逐条比对的用例使用
    /// （字段顺序 mode/mtime_ms/size 与真实 `manifest` 响应一致）。
    fn remote_response(entries: Vec<(&str, i64, u64, u64)>) -> ManifestResponse {
        let entries_json: Vec<_> = entries
            .into_iter()
            .map(|(path, mode, mtime_ms, size)| serde_json::json!({"kind": "file", "path": path, "mode": mode, "mtimeMs": mtime_ms, "size": size}))
            .collect();
        serde_json::from_value(serde_json::json!({"manifestVersion": 1, "entries": entries_json})).unwrap()
    }

    /// 内容身份测试用（design/43 §4.2）：构造带 sha256 的远端 file 条目。
    fn remote_response_with_hash(entries: Vec<(&str, i64, u64, u64, &str)>) -> ManifestResponse {
        let entries_json: Vec<_> = entries
            .into_iter()
            .map(|(path, mode, mtime_ms, size, sha256)| {
                serde_json::json!({"kind": "file", "path": path, "mode": mode, "mtimeMs": mtime_ms, "size": size, "sha256": sha256})
            })
            .collect();
        serde_json::from_value(serde_json::json!({"manifestVersion": 1, "entries": entries_json})).unwrap()
    }

    /// 🔴 **回归守卫（2026-09-16，qa 真机发现的缺陷）**：工作树**完全干净**、但目录里存在
    /// 被 `.gitignore` 挡住的未跟踪文件时，`has_uncommitted_changes()` 必须是 **false**。
    ///
    /// 【这条测试复现的真实形状】forge 自己每次运行都会写 `.forge/logs/job_*.log`、
    /// `.forge/state/builds.json`，真实工程还必然有 `build/`、`node_modules/`、
    /// `local.properties`……它们全都被 gitignore 挡住 ⇒ 拿 `is_empty()` 判脏会**恒为 true**，
    /// 于是 `clientGitDirty` 再也区分不出"干净"与"真有改动"。qa 的真机四档对照：
    ///
    /// ```text
    ///   干净树·首次跑 / 第二次跑 / 已提交 .forge/.gitignore  → 1
    ///   真有未提交改动                                        → 1   ← 同值，区分不出来
    ///   非 git 目录                                           → NULL（只有这档对）
    /// ```
    ///
    /// 【为什么必须有这条、而不是只靠 qa 那条端到端用例】qa 的用例要真 manager + 真 CLI + 读生产
    /// 库，进不了这个仓库的 CI；这条用**真 git 仓库**在单测层复现同一个形状，代价是毫秒级。
    /// 两者覆盖的层不同：这条守"判据本身对不对"，qa 那条守"端到端真的落对了库"。
    ///
    /// 【为什么两个断言并排放】`is_empty()` 与 `has_uncommitted_changes()` 在同一个仓库上
    /// **必须给出相反的答案**——并排断言才能证明这不是"顺手改了个名字"，而是真的换了一个问题。
    #[tokio::test]
    async fn a_clean_tree_with_gitignored_artifacts_is_not_dirty() {
        let dir = temp_dir("gitignored-artifacts");
        git(&dir, &["init", "-q"]);
        // forge 的产物目录 + 工程自己的构建产物，都是"必然被 gitignore 挡住"的典型。
        std::fs::write(dir.join(".gitignore"), ".forge/\nbuild/\n").unwrap();
        std::fs::write(dir.join("main.kt"), "fun main() {}").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        // forge 跑过一次之后磁盘上的样子：`.forge/` 下有它自己写的日志与 state，
        // 还有一份构建产物。**一个 tracked 文件都没动**。
        std::fs::create_dir_all(dir.join(".forge/logs")).unwrap();
        std::fs::create_dir_all(dir.join(".forge/state")).unwrap();
        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join(".forge/logs/job_abc.log"), "log line\n").unwrap();
        std::fs::write(dir.join(".forge/state/builds.json"), "{}").unwrap();
        std::fs::write(dir.join("build/out.bin"), "artifact").unwrap();

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");

        // ① 正对照：先证明这个场景**真的**产出了"被忽略的未跟踪文件"。
        //    没有这一条的话，`.gitignore` 没生效（比如少了 `add .` 那个提交）也会让下面那条通过——
        //    而测试仍然全绿，属于"探针坏了但输出和成功同形"（§91）。
        assert!(
            !changed.ignored_untracked.is_empty(),
            "这个场景必须产出一批被忽略的未跟踪文件，否则下面那条断言什么都没测到；实际 {changed:?}"
        );
        assert!(
            changed.tracked_changes.is_empty(),
            "这个仓库一个 tracked 文件都没动过；实际 {changed:?}"
        );

        // ② 被修复的判据：干净就是干净。
        assert!(
            !changed.has_uncommitted_changes(),
            "工作树干净（变化全在被 gitignore 挡住的文件里）⇒ 必须判成不脏；实际 {changed:?}"
        );
        // ③ 另一个判据在同一个仓库上给出相反的答案——这正是这次缺陷的形状，
        //    并排放着写，防止将来有人把它们当成同一个东西合并回去。
        assert!(
            !changed.is_empty(),
            "`is_empty()` 问的是'同步有没有东西要处理'，这个仓库有 ⇒ 它当然不空。\
             它与 ② 必须相反，否则说明两个判据又被合并成一个了"
        );

        // ④ 反向对照：**真有改动时必须判脏**——否则一个恒返回 false 的实现也能通过上面两条
        //    （§㊸：有没有一个更笨的实现也能通过我这条验收）。
        std::fs::write(dir.join("main.kt"), "fun main() { println(1) }").unwrap();
        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(
            changed.has_uncommitted_changes(),
            "改了一个 tracked 文件 ⇒ 必须判脏；实际 {changed:?}"
        );

        // ⑤ 新增的、**未被 gitignore** 的文件也算未提交改动（`git status` 的 `?` 记录，
        //    解析在 `parse_porcelain_v2_z` 里）——别把判据收窄成"只看已跟踪文件"。
        git(&dir, &["checkout", "-q", "--", "main.kt"]);
        std::fs::write(dir.join("new-file.kt"), "brand new").unwrap();
        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(
            changed.has_uncommitted_changes(),
            "新增未跟踪且未被忽略的文件同样是未提交改动；实际 {changed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 **方案 B 的守卫（2026-09-16 team-lead 拍板）**：forge 自己写进工程的**接入文件**
    /// （`.forge/.gitignore`、`.forge/config.toml`）不算"用户有未提交改动"。
    ///
    /// 【为什么必须有这一档】qa 的 `clean` 档在真机上仍然读到 1：她的 fixture 在**首次跑 forge
    /// 之前**就 commit 了所有东西，forge 随后落下的 `.forge/.gitignore` 是**未跟踪且未被忽略**
    /// 的文件（它不被自身忽略是刻意的——`.forge/.gitignore` 白名单里的 `!.gitignore`，设计上就
    /// 要求用户把它提交进去）⇒ `git status` 真的报它。两个真实接入工程（acme_android /
    /// acme_iOS）都把它提交了，所以**真实场景下两版实现同值**；这一档守的是"新工程、用户还
    /// 没来得及提交它"这个窗口期。
    ///
    /// ⚠️ 【本用例的场景与 `a_clean_tree_with_gitignored_artifacts_is_not_dirty` 的关键差别】
    /// 那条的工程有一份**根 `.gitignore` 把 `.forge/` 整个挡住**；这条**故意没有**——`qa 的
    /// clean 形态就是没有**。少了这个差别，`.forge/.gitignore` 会落进 `ignored_untracked`，
    /// 于是"排除"这段代码**根本不会被走到**，测试全绿而什么都没测到（§91）。
    #[tokio::test]
    async fn forge_access_files_alone_do_not_count_as_user_changes() {
        let dir = temp_dir("forge-access-files");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("main.kt"), "fun main() {}").unwrap();
        std::fs::create_dir_all(dir.join(".forge")).unwrap();
        std::fs::write(dir.join(".forge/config.toml"), "name = \"x\"\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        // forge 首次运行落下的接入文件——白名单要求提交它，所以它**不被自己忽略**。
        std::fs::write(dir.join(".forge/.gitignore"), "*\n!.gitignore\n!config.toml\n").unwrap();

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");

        // ① 正对照：先证明 git **真的**把这个文件报成了未提交改动。
        //    没有这一条，下面那条断言可能只是因为"这个文件压根没进 git 报出来的集合"而通过——
        //    那样测的是别的东西，而输出和成功同形（§91）。
        //    ⚠️ 判据用 `git_reports_change` 而不是写死某个桶名：这是**新增**文件 ⇒ 落 `untracked`
        //    （② 那次修复把 `?` 从 `tracked_changes` 拆了出去，见 `GitChangedPaths` 字段注释）。
        //    这里要的是"git 报了它"，不是"它落在哪个桶"。
        assert!(
            git_reports_change(&changed, ".forge/.gitignore"),
            "正对照失败：`.forge/.gitignore` 必须在 git 报出来的改动里（否则下面那条断言什么都没测到）；实际 {changed:?}"
        );
        // ② 被拍板的判据：只有 forge 接入文件未提交 ⇒ 对用户而言是干净的。
        assert!(
            !changed.has_uncommitted_changes(),
            "只有 forge 自己写的 `.forge/.gitignore` 未提交 ⇒ 不该算用户有未提交改动；实际 {changed:?}"
        );

        // ③ 反向守卫（qa 按 §㊸ 提的"更笨的实现也能通过验收"）：用户**自己的**点文件必须
        //    仍然判脏——否则一个 `.startsWith('.')` 或"只要路径以点开头就跳过"的粗糙实现
        //    会把它藏起来，页面显示"干净"而实际有改动，那是**假阴性**，比多报一次脏危险得多。
        for (user_file, why) in [
            (".env", "用户自己的点文件"),
            (".editorconfig", "用户自己的点文件"),
            (".github/workflows/ci.yml", "用户自己的点目录（两级）"),
        ] {
            let path = dir.join(user_file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "user content\n").unwrap();
            let changed = changed_paths_since_head(&dir).await.expect("不应失败");
            assert!(
                changed.has_uncommitted_changes(),
                "{why}（{user_file}）必须判脏，不能被排除逻辑顺手藏起来；实际 {changed:?}"
            );
            let _ = std::fs::remove_file(&path);
        }

        // ④ 排除的是**那两个具体路径**，不是"整个 `.forge/` 目录"这个形状。
        //
        //    怎么让 `.forge/` 下的文件**真的**被 git 报出来：把 `.forge/.gitignore` 换成
        //    **旧黑名单形态**（只 `logs/` 一行）——这是真实世界里"用户手改过、forge 保守不碰"
        //    的形态（见 `ensure_forge_gitignore` 的文档），此时 `.forge/` 下的其它东西不再被 `*`
        //    兜住，`git status` 会真的报它们（它们是**新增文件** ⇒ 落 `untracked`）。
        std::fs::write(dir.join(".forge/.gitignore"), "logs/\n").unwrap();
        std::fs::write(dir.join(".forge/notes.txt"), "user note\n").unwrap();
        std::fs::create_dir_all(dir.join(".forge/sub")).unwrap();
        std::fs::write(dir.join(".forge/sub/.gitignore"), "x/\n").unwrap();
        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        // 正对照：先证明这两个路径**确实**被 git 报出来了（否则下面那两条断言什么都没测到）。
        for p in [".forge/notes.txt", ".forge/sub/.gitignore"] {
            assert!(
                git_reports_change(&changed, p),
                "正对照失败：{p} 应该在 git 报出来的改动里；实际 {changed:?}"
            );
        }
        assert!(
            changed.has_uncommitted_changes(),
            "`.forge/` 下**非白名单**的东西（用户自己放的 notes.txt / 嵌套的 sub/.gitignore）\
             必须判脏——排除的只有那两个具体路径，不是'跳过整个 .forge/'这个形状；实际 {changed:?}"
        );
        let _ = std::fs::remove_file(dir.join(".forge/notes.txt"));
        let _ = std::fs::remove_file(dir.join(".forge/sub/.gitignore"));

        // ⑤ 另一个方向：`.forge/config.toml` 被**改过且没提交**，同样算 forge 接入文件 ⇒ 不脏。
        //    它比 `.gitignore` 更容易被人质疑（里面有用户的 token），所以单独钉一条。
        //    （④ 之后 `.forge/.gitignore` 已是旧黑名单形态，但那不影响这一档——它同样是接入文件。）
        let cfg = dir.join(".forge/config.toml");
        std::fs::write(&cfg, "name = \"y\"\n").unwrap();
        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(
            changed.tracked_changes.contains(".forge/config.toml"),
            "正对照失败：改过的 `.forge/config.toml` 应该在 git 报出来的改动里；实际 {changed:?}"
        );
        assert!(
            !changed.has_uncommitted_changes(),
            "只剩 forge 接入文件有改动 ⇒ 不该算用户有未提交改动；实际 {changed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 **这条钉的是最终裁决（2026-09-16）背后的那一格，也是"只排除未跟踪"方案的致命处。**
    ///
    /// 【场景：老用户 + forge 升级】`.forge/.gitignore` 早期是**黑名单形态**（只有 `logs/`、
    /// `outputs/` 几行）。用户提交过它。之后某次 forge 升级跑起来，`ensure_forge_gitignore`
    /// 把它**自动重写**成白名单形态（`*` + `!.gitignore` + `!config.toml`）——我在这台机器上用
    /// 真二进制实测过：重写**真的发生**（`git status` 出现一条 tracked 的
    /// `1 .M … .forge/.gitignore`），而 forge **从不碰** `.forge/config.toml`。
    ///
    /// ```text
    /// 按路径无条件排除（现实现）      ⇒ 不脏 ✅  迁移对用户完全无感
    /// 只排除"未跟踪状态"下的接入文件   ⇒ 脏 ❌  一次迁移 = 所有老用户同时被误报
    /// ```
    ///
    /// ⇒ 后者是**高频、影响所有用户**的假阳性，比"改了已提交的 config.toml 却没报"这个
    /// **低频**假阴性代价大得多。这正是 team-lead 最后推翻了"只排除未跟踪"那一版裁决的理由。
    /// **没有这条测试，改回"只排除未跟踪"不会有任何东西红**——而它会一次性打穿所有老用户。
    #[tokio::test]
    async fn forge_rewriting_a_committed_gitignore_does_not_make_the_tree_dirty() {
        let dir = temp_dir("gitignore-migration");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("main.kt"), "fun main() {}").unwrap();
        std::fs::create_dir_all(dir.join(".forge")).unwrap();
        std::fs::write(dir.join(".forge/config.toml"), "name = \"x\"\n").unwrap();
        // 老形态：黑名单，且**已被用户提交**。
        std::fs::write(dir.join(".forge/.gitignore"), "logs/\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        // forge 升级后跑起来，把它就地重写成白名单形态（内容与 `ensure_forge_gitignore` 一致）。
        std::fs::write(dir.join(".forge/.gitignore"), crate::config::FORGE_GITIGNORE_CONTENT).unwrap();

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");

        // 正对照：这必须是一条**已跟踪文件的内容修改**（`M`），不是未跟踪新增——两者的判据
        // 走的是不同代码路径，搞错了这条测试就测不到"只排除未跟踪"那个方案的破绽。
        assert!(
            changed.tracked_changes.contains(".forge/.gitignore"),
            "正对照失败：迁移应该表现为一条 tracked 的 M 变更；实际 {changed:?}"
        );
        assert!(
            !changed.has_uncommitted_changes(),
            "forge 自己重写的接入文件不算用户的改动 ⇒ 不脏。\
             这一档如果红了，说明判据被改成了'只排除未跟踪'，全员会在 forge 升级时被误报；\
             实际 {changed:?}"
        );
        // 另一个判据在同一个仓库上给出相反的答案——并排放着，防止两者被合并回去。
        assert!(
            !changed.is_empty(),
            "`is_empty()` 问的是'同步有没有东西要处理'，这里有一条 M ⇒ 它当然不空；实际 {changed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn detects_modified_added_and_deleted_files() {
        let dir = temp_dir("basic");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("modified.txt"), "v1").unwrap();
        std::fs::write(dir.join("deleted.txt"), "gone soon").unwrap();
        std::fs::write(dir.join("unchanged.txt"), "stays the same").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        // 内容变了但 size 和 mode 都保持不变——这正是这次改法要抓住的场景（mtime 版
        // diff 在"两台机器/两个时钟"场景下会漏掉这种改动，git status 版不会）。
        std::fs::write(dir.join("modified.txt"), "v2").unwrap();
        std::fs::remove_file(dir.join("deleted.txt")).unwrap();
        std::fs::write(dir.join("untracked.txt"), "brand new").unwrap();

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert_eq!(
            changed.tracked_changes,
            HashSet::from(["modified.txt".to_string(), "deleted.txt".to_string()]),
            "只有 git 确实知道它相对 HEAD 变了的（1/2/u 三种记录）才该进 tracked_changes：unchanged.txt 没变、untracked.txt 是未跟踪，都不该在这里"
        );
        // 🔴 2026-09-16 修复的锁定项：`untracked.txt` 是 `? ` 记录，而 git 对未跟踪文件
        // **一无所知**（`?` 不含任何相对 HEAD 的断言）⇒ 它必须走"先与对端比对"那条路。
        // 这条断言若失败、且它是重新出现在上面的 tracked_changes 里，就说明分类退回去了
        // ——那正是"同一棵未变更的树连跑两次、传输量逐字节相同"的根因。
        assert_eq!(
            changed.untracked,
            HashSet::from(["untracked.txt".to_string()]),
            "未跟踪文件必须进 untracked（\"先与对端比对\"），不能进 tracked_changes（那一支是无条件重传）"
        );
        assert!(changed.ignored_untracked.is_empty(), "这个测试没有 .gitignore，ignored 集合应该为空");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【reviewer 指出的锁定项】`run_git_status_raw` 传的是 `--untracked-files=all`，不是
    /// 默认的 `normal`——两者的差异只在"新建的未跟踪目录"这一种情况下才会显现，实测过：
    /// `normal` 只报一行目录摘要 `? newdir/`（不展开目录内每个文件），`all` 才会把
    /// `newdir/f1.txt`/`newdir/f2.txt` 各自列成独立记录。`LocalManifest` 只收录文件路径，
    /// 如果这里传的是 `? newdir/`（一个目录路径），`diff_via_git_status` 在 `local.entries`
    /// 里找不到这个 key（entries 的 key 从来都是文件路径，没有 `newdir/` 这种目录路径），
    /// 会把整个新目录判成"delete"（因为"路径不在 local.entries 里"这条规则误判了方向）
    /// ——一整个新增目录会被静默漏传，且不会报错。这条测试钉住"必须是 all"这个选择，
    /// 不是随手传的参数。
    #[tokio::test]
    async fn untracked_files_all_expands_new_directories_into_individual_file_paths() {
        let dir = temp_dir("untracked-dir");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "committed").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        std::fs::create_dir_all(dir.join("newdir")).unwrap();
        std::fs::write(dir.join("newdir/f1.txt"), "f1").unwrap();
        std::fs::write(dir.join("newdir/f2.txt"), "f2").unwrap();

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert_eq!(
            changed.untracked,
            HashSet::from(["newdir/f1.txt".to_string(), "newdir/f2.txt".to_string()]),
            "应该展开成目录内每个文件的独立路径，不能是一行目录摘要（`? newdir/` 这种目录路径在 local.entries 里找不到 key，会被判成一次 delete——而磁盘守卫会发现那个目录还在、把它拦下 ⇒ 结果是这个新目录既没被传也没被删，静默漏传）"
        );
        assert!(changed.tracked_changes.is_empty(), "这个仓库里没有任何 tracked 文件被改动，tracked_changes 应该为空");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_via_git_status_classifies_by_whether_the_path_currently_exists_on_disk() {
        let mut local = crate::sync::manifest::LocalManifest::default();
        local.entries.insert("exists.txt".to_string(), crate::sync::manifest::LocalEntry::File { mtime_ms: 1, size: 1, mode: 0o644, content_hash: None });

        let mut changed = HashSet::new();
        changed.insert("exists.txt".to_string());
        changed.insert("gone.txt".to_string());

        let diff = diff_via_git_status(&no_disk_root(), &local, &tracked(changed), &remote_response(vec![]), &empty_exclude());
        assert_eq!(diff.upserts, vec!["exists.txt".to_string()]);
        assert_eq!(diff.deletes, vec!["gone.txt".to_string()]);
    }

    #[tokio::test]
    async fn detects_a_content_only_change_that_keeps_size_and_mode_identical() {
        // 这条测试直接对应团队讨论里"字符数刚好一样长的内容修改"那个场景——mtime+size+mode
        // 版本的 diff 会漏掉它，git status 版本不会，这是这次改法要解决的核心问题，
        // 单独写一条测试钉住它。
        let dir = temp_dir("same-size-content-change");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("config.txt"), "value=AAAA").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        std::fs::write(dir.join("config.txt"), "value=BBBB").unwrap(); // 同样长度，内容不同

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(changed.tracked_changes.contains("config.txt"), "size 和长度都没变的内容修改也应该被检测到");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rename_produces_both_old_path_as_delete_and_new_path_as_upsert() {
        let dir = temp_dir("rename");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("old_name.txt"), "content for rename detection padding padding padding").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        git(&dir, &["mv", "old_name.txt", "new_name.txt"]);

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(changed.tracked_changes.contains("old_name.txt"), "rename 的旧路径应该出现在变化集合里（后续会被判成 delete）");
        assert!(changed.tracked_changes.contains("new_name.txt"), "rename 的新路径应该出现在变化集合里（后续会被判成 upsert）");

        let mut local = crate::sync::manifest::LocalManifest::default();
        local.entries.insert("new_name.txt".to_string(), crate::sync::manifest::LocalEntry::File { mtime_ms: 1, size: 1, mode: 0o644, content_hash: None });
        let diff = diff_via_git_status(&no_disk_root(), &local, &changed, &remote_response(vec![]), &empty_exclude());
        assert_eq!(diff.upserts, vec!["new_name.txt".to_string()], "新路径此刻磁盘上存在，应该判成 upsert");
        assert_eq!(diff.deletes, vec!["old_name.txt".to_string()], "旧路径此刻磁盘上已经不存在，应该判成 delete，不需要为 rename 单独写分支");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_with_a_space_in_its_name_is_parsed_correctly_not_split_on_the_space() {
        let dir = temp_dir("space-in-name");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("with space.txt"), "hello").unwrap();

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert_eq!(changed.untracked, HashSet::from(["with space.txt".to_string()]), "带空格的文件名应该原样出现，不应该被按空格切碎成两个错误的路径");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_porcelain_v2_z_rejects_unrecognized_record_types_instead_of_silently_dropping_them() {
        let raw = b"X garbage record\0";
        let result = parse_porcelain_v2_z(raw);
        assert!(result.is_err(), "无法识别的记录类型应该报错，不应该被静默忽略——静默忽略会让某类真实变化悄悄不被同步");
    }

    /// #30 与本次修复共用的测试夹具：一个 `.gitignore` 忽略 `local.properties` 的仓库，
    /// 本地磁盘上真实存在这个文件。返回临时目录（测试结束自行 `remove_dir_all`）。
    async fn repo_with_gitignored_local_properties() -> std::path::PathBuf {
        let dir = temp_dir("gitignored-not-forge-excluded");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), "local.properties\n").unwrap();
        std::fs::write(dir.join("build.gradle"), "// stub").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        // local.properties：Android SDK 路径配置，构建必需，但几乎总是被 .gitignore 忽略
        // ——真实场景里最常见的那个例子，不是随手编的路径名。
        std::fs::write(dir.join("local.properties"), "sdk.dir=/opt/android-sdk").unwrap();
        dir
    }

    /// #30 核心回归（本次修复后保留原语义、只拆成两类）——deploy-runner 真实环境复测
    /// 揪出的静默数据丢失：`local.properties` 这类"被 `.gitignore` 忽略、但 forge
    /// `sync.exclude` 从来没排除"的文件，之前会被完全静默漏传（没有报错、没有警告）。
    ///
    /// 本次修复把它从 `tracked_changes` 里拆进 `ignored_untracked`，判据也改成"跟
    /// runner 侧 manifest 逐条比对"，但**当 remote 没有这个文件、或比对不一致时，必须
    /// 照旧 upsert**——这是 #30 的原始语义，一字不改地守住。本测试同时锁定拆分本身：
    /// `local.properties` 必须进 `ignored_untracked`（不是 `tracked_changes`）。
    #[tokio::test]
    async fn gitignored_file_not_excluded_by_forge_upserts_when_remote_lacks_it_or_differs() {
        let dir = repo_with_gitignored_local_properties().await;

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(
            changed.ignored_untracked.contains("local.properties"),
            "被 .gitignore 忽略的文件必须进 ignored_untracked 集合（list_ignored_untracked_files 没生效的话这里会漏掉）"
        );
        assert!(
            !changed.tracked_changes.contains("local.properties"),
            "被 .gitignore 忽略的文件不该进 tracked_changes——那是 git status 的管辖范围，git 对 ignored 文件一无所知"
        );

        let mut local = crate::sync::manifest::LocalManifest::default();
        local.entries.insert("local.properties".to_string(), crate::sync::manifest::LocalEntry::File { mtime_ms: 1, size: 12, mode: 0o644, content_hash: None });
        // forge 的 sync.exclude 里从来没有排除过它——空 globset 就是这个语义。

        // 场景①：remote 里没有这个文件（首次同步/runner 上什么都没有）——没有任何证据
        // 可以跳过，必须 upsert（宁可多传不能少传）。
        let remote_missing = remote_response(vec![]);
        let diff_missing = diff_via_git_status(&no_disk_root(), &local, &changed, &remote_missing, &empty_exclude());
        assert!(
            diff_missing.upserts.contains(&"local.properties".to_string()),
            "remote 里没有这个文件时必须 upsert——否则退回 #30 的静默漏传，实际 diff: {diff_missing:?}"
        );

        // 场景②：remote 里有但 mtime 不一致——必须 upsert（判据与 diff 一致：三者全同才跳过）。
        let remote_stale = remote_response(vec![("local.properties", 0o644, 0, 12)]);
        let diff_stale = diff_via_git_status(&no_disk_root(), &local, &changed, &remote_stale, &empty_exclude());
        assert!(
            diff_stale.upserts.contains(&"local.properties".to_string()),
            "remote 里有但 mtime/size/mode 不一致时必须 upsert——否则 mtime 不同步的改动会被静默漏传，实际 diff: {diff_stale:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本次修复的新语义（跟上面 #30 那条是一对，合起来才能区分三种实现）：
    /// `local.properties` 被 `.gitignore` 忽略，但它**已经传上 runner 且完全一致**
    /// （mode/mtime_ms/size 三者全同）——此时必须**不**出现在 upserts 里，否则就是
    /// 27787 个 VuePress 缓存文件被整包重传的那个 bug：git 对 ignored 文件一无所知，
    /// 没有资格替它们拍板"每次都传"。
    #[tokio::test]
    async fn gitignored_file_fully_matching_remote_is_skipped() {
        let dir = repo_with_gitignored_local_properties().await;

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");

        let mut local = crate::sync::manifest::LocalManifest::default();
        // 与 remote 完全一致的字段（含内容身份 hash，design/43 §4.2 判同合同）。
        local.entries.insert("local.properties".to_string(), crate::sync::manifest::LocalEntry::File {
            mtime_ms: 7,
            size: 12,
            mode: 0o644,
            content_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
        });

        let remote_identical = remote_response_with_hash(vec![(
            "local.properties",
            0o644,
            7,
            12,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )]);
        let diff = diff_via_git_status(&no_disk_root(), &local, &changed, &remote_identical, &empty_exclude());
        assert!(
            !diff.upserts.contains(&"local.properties".to_string()),
            "remote 里已有且内容身份相同的 ignored 文件必须跳过——否则 27787 个缓存文件每次都被整包重传，实际 diff: {diff:?}"
        );
        assert!(diff.deletes.is_empty(), "全同的 ignored 文件既不该 upsert 也不该 delete: {diff:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一个只有**已提交的** `a.txt`、外加一个**未跟踪且未被忽略**的 `notes.txt` 的仓库。
    /// `notes.txt` 刻意不匹配任何 `.gitignore` 规则——它测的是 `? <path>` 那一类，不是
    /// `ignored_untracked` 那一类（后者由 `repo_with_gitignored_local_properties` 覆盖）。
    /// 两者判据相同、来源不同，**必须各有一条测试**，否则"两类共用一个判据"这个设计会把
    /// 其中一条的来源悄悄测没了。
    async fn repo_with_untracked_file() -> std::path::PathBuf {
        let dir = temp_dir("untracked-match");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "committed").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("notes.txt"), "untracked content").unwrap();
        dir
    }

    /// 🔴 **本次修复（2026-09-16）的核心锁定项**：未跟踪文件与 remote 三者全同时**必须跳过**。
    ///
    /// 修复前 `? <path>` 被归进 `tracked_changes`，那一支是**无条件 upsert** ⇒ 同一个未跟踪
    /// 文件每次同步都被重传。真机上的形态是：同一棵**未变更**的树连跑两次，`SyncChangeset`
    /// 的 `body_length` 逐字节相同（实测都是 3476590，对应 53 个文件 / ≈3.3 MiB）。
    ///
    /// ⚠️ **这条测试的判别力来自"两行断言配对"**：只断言"不进 upserts"是不够的——
    /// 一个"永远不传未跟踪文件"的实现同样能让它通过。所以上面必须先断言它**进了
    /// `untracked`**、再断言全同时不进 upserts（下面那条配对的测试断言"不一致时必须传"）。
    #[tokio::test]
    async fn untracked_file_matching_remote_is_not_re_sent() {
        let dir = repo_with_untracked_file().await;

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(changed.untracked.contains("notes.txt"), "未跟踪文件必须进 untracked 集合（`? <path>` 那类），实际: {changed:?}");
        assert!(
            !changed.tracked_changes.contains("notes.txt"),
            "未跟踪文件不该进 tracked_changes——进那里就等于每次无条件重传（本次修复的根因）"
        );

        let mut local = crate::sync::manifest::LocalManifest::default();
        // 两边填同一组值（含内容身份 hash）：`entry_matches` 比的是 `local.entries` 与 `remote`
        // 两份**账本**，不读磁盘。这正是 runner 侧 changeset 应用时
        // `set_mtime(client 发来的 mtime_ms)` 之后两边应有的样子。
        local.entries.insert("notes.txt".to_string(), crate::sync::manifest::LocalEntry::File {
            mtime_ms: 7,
            size: 12,
            mode: 0o644,
            content_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
        });

        let diff = diff_via_git_status(
            &no_disk_root(),
            &local,
            &changed,
            &remote_response_with_hash(vec![(
                "notes.txt",
                0o644,
                7,
                12,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )]),
            &empty_exclude(),
        );
        assert!(
            !diff.upserts.contains(&"notes.txt".to_string()),
            "remote 里已有且内容身份相同的未跟踪文件必须跳过——不跳就是每次重传，实际 diff: {diff:?}"
        );
        assert!(diff.deletes.is_empty(), "全同的未跟踪文件既不该 upsert 也不该 delete: {diff:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 上一条的配对项：**跳过只发生在三者全同的时候**。remote 没有它、或 mtime/size/mode
    /// 任一不同（= 内容真的改过），都必须照旧 upsert——否则这次修复就变成了"未跟踪文件
    /// 永远不传"，那比"多传"严重得多（静默漏传）。
    #[tokio::test]
    async fn untracked_file_is_still_upserted_when_remote_lacks_it_or_differs() {
        let dir = repo_with_untracked_file().await;
        let changed = changed_paths_since_head(&dir).await.expect("不应失败");

        let mut local = crate::sync::manifest::LocalManifest::default();
        local.entries.insert("notes.txt".to_string(), crate::sync::manifest::LocalEntry::File { mtime_ms: 7, size: 12, mode: 0o644, content_hash: None });

        // 场景①：remote 里压根没有它（首次同步 / 换了一台 runner）。
        let diff_missing = diff_via_git_status(&no_disk_root(), &local, &changed, &remote_response(vec![]), &empty_exclude());
        assert!(
            diff_missing.upserts.contains(&"notes.txt".to_string()),
            "remote 里没有这个未跟踪文件时必须 upsert——否则就是静默漏传，实际 diff: {diff_missing:?}"
        );

        // 场景②：remote 里有，但都是旧值（内容真的改过：size 从 12 变成 5）。
        let diff_stale = diff_via_git_status(&no_disk_root(), &local, &changed, &remote_response(vec![("notes.txt", 0o644, 0, 5)]), &empty_exclude());
        assert!(
            diff_stale.upserts.contains(&"notes.txt".to_string()),
            "改过之后的未跟踪文件必须重新上传（判据是三者全同才跳过），实际 diff: {diff_stale:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本次修复的回归：一个**从未被 git 跟踪、又已被删除**的文件，`git status` 和
    /// `git ls-files --others --ignored` 都看不见它（不在 index、不在工作区），所以
    /// 三个集合都不在（`tracked_changes` / `untracked` / `ignored_untracked`）——唯一能发现
    /// "它该被删掉"的途径是拿 runner 侧 manifest（remote）的 key 跟本地比对：remote 有、
    /// 本地没有 ⇒
    /// delete。旧代码只遍历本地 git 能看见的两个集合，永远走不到这条，删除被静默丢失。
    #[test]
    fn deleted_never_tracked_file_is_detected_via_remote_manifest() {
        // 本地已删：LocalManifest（WalkDir 扫出来的当前磁盘状态）里没有它。
        let local = crate::sync::manifest::LocalManifest::default();
        // git 完全看不见它：三个集合都为空（这是最纯粹的盲区——调用方甚至不会拉 remote）。
        let changed = GitChangedPaths::default();
        // 远端 workspace 里它还在（上一次同步传上去了，这次本地删了）。
        let remote = remote_response(vec![("deleted-never-tracked.txt", 0o644, 0, 42)]);

        let diff = diff_via_git_status(&no_disk_root(), &local, &changed, &remote, &empty_exclude());
        assert!(
            diff.deletes.contains(&"deleted-never-tracked.txt".to_string()),
            "从未跟踪且已删的文件必须靠 remote manifest 发现并记成 delete——旧代码两个集合都为空、走不到这条，实际 diff: {diff:?}"
        );
    }

    /// #30 完成标准的第二项：`diff_via_git_status` 本身必须把 forge `sync.exclude` 当成
    /// 唯一权威判据——一个被 forge 排除的路径，就算 git 报告它变了（接入 `list_ignored_
    /// untracked_files` 之后 git 层面会报告很多被忽略的路径），也不该出现在 diff 里，
    /// 不管它此刻在不在
    /// `local.entries` 里（纯单元测试，不依赖真实 git 进程，专门锁定这个函数自己的过滤
    /// 逻辑，不是端到端集成行为）。
    #[test]
    fn diff_via_git_status_excludes_paths_matched_by_forge_sync_exclude_even_if_git_reports_them_changed() {
        // 真实 build_local 形态：被 forge exclude 的路径不会进入 local manifest；remote 仍可能
        // 残留旧条目，所以 tracked_changes 和 d4ae336 新增的 remote 对称删除都必须独立过滤。
        // 旧测试把路径塞进 local 且 remote 为空，删掉新循环里的 exclude 也会全绿（变异实测
        // 12/12 通过），无法区分正确实现与「remote 有、local 没就一律删」的笨实现。
        let local = crate::sync::manifest::LocalManifest::default();

        let mut changed = HashSet::new();
        changed.insert("build/output.apk".to_string());

        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new("build/**").unwrap());
        let exclude = builder.build().unwrap();

        let diff = diff_via_git_status(&no_disk_root(), &local,
            &tracked(changed),
            &remote_response(vec![("build/output.apk", 0o644, 1, 1)]),
            &exclude,
        );
        assert!(
            diff.upserts.is_empty() && diff.deletes.is_empty(),
            "被 forge sync.exclude 排除的路径不该出现在 diff 里，不管 git/remote 怎么报告它: {diff:?}"
        );
    }

    /// #30 完成标准的第二项，端到端版本：一个既被 `.gitignore` 忽略、又在 forge
    /// `sync.exclude` 里的目录（`build/` 是最典型的例子——几乎所有工程的 `.gitignore`
    /// 都会忽略它，forge 自己的默认排除规则也一定会排除它），确认不会因为这次改动意外
    /// 开始同步进去——`changed_paths_since_head` 这一层允许看到它（这是它的职责边界，
    /// 见函数文档），真正兜底不泄漏的是 `diff_via_git_status` 那道 forge exclude 过滤。
    #[tokio::test]
    async fn a_directory_ignored_by_both_gitignore_and_forge_exclude_stays_excluded_end_to_end() {
        let dir = temp_dir("both-excluded");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(dir.join("a.txt"), "committed").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/output.apk"), "binary-ish").unwrap();

        let changed = changed_paths_since_head(&dir).await.expect("不应失败");
        assert!(
            changed.ignored_untracked.contains("build/output.apk"),
            "git 层面应该能看到它（list_ignored_untracked_files 用 git ls-files 展开成文件级路径）——过滤是 diff_via_git_status 那一步该做的事，不是 changed_paths_since_head"
        );

        // 故意不把 build/output.apk 放进 local：跟真实场景一致，build_local 本身用同一个
        // exclude 扫描，从来不会把它收进 entries。
        let local = crate::sync::manifest::LocalManifest::default();

        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new("build/**").unwrap());
        let exclude = builder.build().unwrap();

        let diff = diff_via_git_status(&no_disk_root(), &local, &changed, &remote_response(vec![]), &exclude);
        assert!(
            diff.upserts.is_empty() && diff.deletes.is_empty(),
            "既被 .gitignore 忽略又被 forge sync.exclude 排除的文件，不应该因为这次改动意外开始同步/被判成 delete: {diff:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 统一守卫的正面用例（**平台无关，Linux CI 也跑**）。
    ///
    /// 造一个「`local.entries` 里没有、但磁盘上真实存在」的状态——这正是 daemon 陈旧
    /// watcher manifest 的形态（按旧 exclude 维护、或漏了 OS 事件）。修复前 remote 对称
    /// 循环会把它判成 delete，**而它是一个用户本地真实存在的文件，删下去就是远端数据丢失**。
    ///
    /// ⚠️ 变异验证：把 `diff_via_git_status` 里那句 `symlink_metadata().is_ok()` 守卫删掉，
    /// 这条必须变红。删掉之后 deletes 会变成 `["still_here.txt"]`。
    #[test]
    fn deletes_never_contain_a_file_that_still_exists_on_disk() {
        let dir = temp_dir("guard-still-on-disk");
        std::fs::write(dir.join("still_here.txt"), b"local file that the manifest forgot").unwrap();

        // local 账本是"陈旧"的：磁盘上有 still_here.txt，账本里没有。
        let local = crate::sync::manifest::LocalManifest::default();
        // remote 账本里有它（上一次同步推上去的）。
        let remote = remote_response(vec![("still_here.txt", 0o644, 1, 35)]);

        let diff = diff_via_git_status(&dir, &local, &GitChangedPaths::default(), &remote, &empty_exclude());

        assert!(
            diff.deletes.is_empty(),
            "文件在磁盘上真实存在，绝不能因为它不在 local 账本里就删远端的那份；实际 deletes={:?}",
            diff.deletes
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 对照组：**真的被删掉的文件仍然要进 deletes**。
    ///
    /// 没有这条，上面那条可以被「永远不删」这个最笨的实现通过（§㊸：先问「有没有一个更笨的
    /// 实现，也能通过我这条验收？」）。两条一起才钉住"守卫拦的是误删，不是所有删除"。
    #[test]
    fn deletes_still_contain_a_file_that_is_really_gone() {
        let dir = temp_dir("guard-really-gone");
        // 故意什么都不写：really_gone.txt 在磁盘上不存在。

        let local = crate::sync::manifest::LocalManifest::default();
        let remote = remote_response(vec![("really_gone.txt", 0o644, 1, 10)]);

        let diff = diff_via_git_status(&dir, &local, &GitChangedPaths::default(), &remote, &empty_exclude());

        assert_eq!(diff.deletes, vec!["really_gone.txt".to_string()], "磁盘上确实没有了的文件必须照常删");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 case-only rename 回归（d4ae336 引入，2026-09-01 复核发现）。
    ///
    /// **只在 case-insensitive 文件系统上有意义**：macOS 默认 APFS 大小写不敏感、git
    /// `core.ignorecase` 默认 true ⇒ `Foo.kt` 改名成 `foo.kt` 时 `git status --porcelain=v2`
    /// **完全无输出**（实测确认，不是推断）。于是：
    ///   - `tracked_changes` 空          ⇒ `foo.kt` 不会被 upsert
    ///   - `local.entries`（读磁盘名）    ⇒ `foo.kt`
    ///   - `remote.entries`（Linux runner）⇒ `Foo.kt`
    ///   - 对称循环 `contains_key("Foo.kt")` = false ⇒ 删掉远端的 `Foo.kt`
    ///
    /// 净效果：**远端文件彻底消失，而 client 报「同步成功」**。
    ///
    /// ⚠️ **这条在 Linux CI 上不跑**（`cfg(target_os = "macos")`）——**"CI 全绿"不代表这条
    /// 被覆盖过**。它的平台无关替身是上面那条 `deletes_never_contain_a_file_that_still_exists_on_disk`
    /// （同一道守卫、不同成因）。够不到的就写够不到，不从表里删掉（§㊿）。
    #[cfg(target_os = "macos")]
    #[test]
    fn case_only_rename_must_not_delete_the_remote_file_and_must_upsert_the_new_name() {
        let dir = temp_dir("guard-case-rename");
        // 磁盘上是小写（改名后的真实名字）
        std::fs::write(dir.join("foo.kt"), b"content").unwrap();

        let mut local = crate::sync::manifest::LocalManifest::default();
        local.entries.insert("foo.kt".to_string(), crate::sync::manifest::LocalEntry::File { mtime_ms: 1, size: 7, mode: 0o644, content_hash: None });
        // remote（Linux，大小写敏感）里还是改名前的大写
        let remote = remote_response(vec![("Foo.kt", 0o644, 1, 7)]);

        let diff = diff_via_git_status(&dir, &local, &GitChangedPaths::default(), &remote, &empty_exclude());

        assert!(diff.deletes.is_empty(), "仅大小写改名不是删除，远端那份不能删；实际 deletes={:?}", diff.deletes);
        assert_eq!(
            diff.upserts,
            vec!["foo.kt".to_string()],
            "光不删还不够——磁盘上的新名字必须被传上去，否则远端永远停在旧大小写；实际 upserts={:?}",
            diff.upserts
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn has_uncommitted_changes_since_head_matches_full_check_without_listing_ignored() {
        let dir = temp_dir("fast-dirty-check");
        git(&dir, &["init", "-q"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        git(&dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join(".gitignore"), "ignored.bin\n.forge/logs/\n").unwrap();
        std::fs::write(dir.join("Main.kt"), b"v1").unwrap();
        git(&dir, &["add", ".gitignore", "Main.kt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        std::fs::write(dir.join("ignored.bin"), b"ignored-content").unwrap();
        std::fs::create_dir_all(dir.join(".forge/logs")).unwrap();
        std::fs::write(dir.join(".forge/logs/run.log"), b"log").unwrap();

        let full_clean = changed_paths_since_head(&dir).await.unwrap().has_uncommitted_changes();
        let fast_clean = has_uncommitted_changes_since_head(&dir).await.unwrap();
        assert!(!full_clean && !fast_clean, "仅含被 .gitignore 忽略的产物时，fast 与 full 都必须判定为 clean");

        std::fs::write(dir.join("Main.kt"), b"v2").unwrap();
        let full_dirty = changed_paths_since_head(&dir).await.unwrap().has_uncommitted_changes();
        let fast_dirty = has_uncommitted_changes_since_head(&dir).await.unwrap();
        assert!(full_dirty && fast_dirty, "tracked 变更时，fast 与 full 都必须判定为 dirty");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
