//! Native v2 **目录产物**（`.app` / `.xcarchive` / `.dSYM`）拉取引擎。
//!
//! 【设计意图】把"远端一棵已经算好 hash 的目录树"在本地**逐字节重建**出来，同时满足三件
//! 互相拉扯的事：① 只传变化的部分（实测 554MB 模拟器 `.app` 里主二进制单独占 419MB，
//! 整棵重传一次就是几十秒）；② 每个叶子都必须按 manifest 声明的 hash 校验，**不许因为
//! "缓存里有"就跳过校验**；③ 要么拿到完整正确的一棵树，要么本地保持原样——绝不能留半棵树。
//!
//! 【为什么是"内容寻址缓存 + 临时目录组装 + rename 换入"，而不是就地覆盖】
//! 就地写会造出**混合代次的产物**：写到第 300 个文件时断连，本地就成了"上一版 + 这一版的
//! 一部分"，而 `.app` 缺一个资源或主二进制是半截的，`simctl install` 报出来的错跟真实原因
//! （拉取中断）毫无关系——用户会去怀疑构建。三段式让"换入"退化成 rename（同分区原子），
//! 失败时临时树整个丢掉、旧的还在原位。
//! 这条也正是 runner 侧 sync 踩过的坑（`b7762a5`：残留 `.old`/`.incoming` 会让 workspace
//! **永久**同步失败 ENOTEMPTY）⇒ **入口第 ⓪ 步先清扫自己的残留**，不假设上次是干净退出的。
//!
//! 【缓存身份 = 内容 hash，不是路径】manifest 的 `path` 是 runner 的
//! `<stagingRoot>/<jobId>/<executionId>/…` **绝对路径**（`native_artifact.rs:82`），跨 job 必变，
//! 它的 dir tree hash 也因此不能当跨 job 缓存 identity（`docs/design/18` §8.1.2 末尾明写）。
//! 缓存键用内容 sha256 本身，天然免疫路径漂移；`rel` 只决定本地落盘位置。
//!
//! 【缓存命中为什么仍要重算 hash】"缓存里有个叫这个 sha256 的文件"**不是**它内容等于该
//! sha256 的证据——名字是本地写的，内容可能因任何原因变过。命中后重算一次本地 hash
//! （ms～秒级）换来的是"增量不得成为复用错误产物的掩护"（§8.1.2 原文要求）。
//! **省的是网络，不是校验。**
//!
//! 【适用条件】只对**目录型产物根**、**逐根**判定"这一棵里没有任何 Mach-O 叶子"；
//! `.ipa` 这类单个 file 根不适用（容器里没有可探测 Mach-O 是常态，误报过），多根也不能整体
//! any()（会把有/无 Mach-O 的两根抹平，漏报过）。两条都有测试钉住。
//! 它**不覆盖**这一格：bundle 里有内嵌 framework/dylib/appex（都算 Mach-O 叶子），而
//! `CFBundleExecutable` 指着的**主可执行文件本身不是 Mach-O**。那一格三层全空——本函数不响
//! （存在 Mach-O 叶子）、`ArchMismatch` 跳过（该叶子 architectures 为 null）、wrapper 的 `-s`
//! 通过（文本脚本非零字节）。堵它的正确位置在构建端 `lipo -archs "$app/$exec_bin"`（对非
//! Mach-O 直接失败，一次覆盖"错切片"与"不是 Mach-O"两格）；client 侧要堵就得解析 Info.plist
//! 才知道哪个叶子是主可执行——那是构建端语义，不归这层。（native-wrapper-dev 2026-09-04 指出）
//!
//! 【与 `apk_delta` 的分工】`pull::apk_delta` 是**单文件 ZIP** 的 Range 差量，只服务 Android
//! `.apk`；native 侧**不接它**——目录产物按整叶子传输，`.ipa` 将来也只作为 scope 里的一个
//! file 叶子被整取（native 没有 ZIP 差量，别再写"`.ipa` 走 apk_delta"，那句话曾经是假的）。
//! 两者共用的只是"差量 + 校验 + 原子替换"这个设计精神；机制不同：目录没有中央目录可解析，
//! 比对与传输的单位都是文件。
//!
//! 【unix-only】权限位与符号链接走 `std::os::unix`。本 crate 的 CI 与真实使用面都是
//! macOS/Linux；Windows client 是设计文档里的"后续目标平台"，届时需要单独决定 NTFS ACL 映射，
//! 不在这里假装跨平台。
//!
//! 🔴 **2026-09-14（docs/design/34 批次 1）**：这条"unix-only"从注释变成了**编译期约束**
//! ——`pull/mod.rs` 用 `#[cfg(unix)]` 声明这个模块，于是它在非 unix 上**整体不存在**。
//! 这样做的理由是 §3.3 那条边界（"检测到无法安全重建的 symlink 时必须明确失败，不允许静默
//! 跟随/复制/当普通文件"）：模式位与符号链接在 Windows 上**没有可用的映射**，与其在模块里
//! 写一堆 `#[cfg]` 让它"能编译但语义残缺"，不如让它不存在——任何将来在 Windows 上调用它的
//! 代码会**编译失败**（响亮），而不是在运行时静默地少还原一层语义。
//! 目录型 native 产物的 Windows 还原是明确的第一版非目标（§1.2），不在这里假装支持。
//! ⚠️ 不要在文件内再加一个 `#![cfg(unix)]`：那与 `pull/mod.rs` 上那个是重复属性，clippy
//! 的 `duplicated_attributes` 会直接报错（本文件曾经就是这么写的，2026-09-14 修掉）。
//!
//! 🔴 **状态如实记录（docs/design/34 §七 批次 2.5，2026-09-14）**：这个模块**在两个平台上
//! 都没有生产调用点**——它不是"Windows 暂不支持、Unix 已支持"，而是**从未接线**。
//! 实测（2026-09-14）：`grep -rn 'native_dir::' src/ tests/` 只命中本文件自己，以及
//! `api/runner.rs` 里的两条**文档注释**；`RunnerClient::fetch_native_leaf` 的唯一调用者也在
//! 本文件内部（`HttpLeafFetcher`）。同一个目录下的 `pull::orchestrate` / `pull::result` /
//! `pull::apk_delta` 都已接进 `cli/pull.rs`，只有它没有。
//! ⇒ 读到这里时，别把"`.app` 目录差量拉取"当成一个**能做但被平台限制**的能力：它是一份
//! 已完成、没有接线的实现。接线的判据与验收在 docs/design/34 批次 5。
//!
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use forge_proto::generated::get_native_build_response::{
    GetNativeBuildResponseArtifactManifest as RawManifest,
    GetNativeBuildResponseArtifactManifestArtifactsItem as RawEntry,
    GetNativeBuildResponseArtifactManifestArtifactsItemArchitecturesItem as RawArch,
    GetNativeBuildResponseArtifactManifestArtifactsItemType as RawEntryType,
};
use sha2::{Digest, Sha256};

/// 生成的架构枚举是**无字段 enum**（typify 不给 string enum 生成 `as_str()`），这里做唯一一处
/// "协议值 → 字符串"的映射；协议加一个架构值时这里 compile error 不了，但 `expected_arch`
/// 的比较仍然只可能命中这两个值——新增架构时需要同步这一处（与 `cli/ios.rs` 的
/// `SimulatorHostArch` 是同一件事的两个方向）。
fn arch_as_str(arch: &RawArch) -> &'static str {
    match arch {
        RawArch::Arm64 => "arm64",
        RawArch::X8664 => "x86_64",
    }
}

/// 一条目录叶子文件。`rel` 是**相对本次 execution scope** 的路径（POSIX 分隔符），
/// 既是本地落盘相对位置，也是 diff 的比对键。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaf {
    pub rel: String,
    pub sha256: String,
    pub size_bytes: u64,
    /// 清单里该叶子的 `executableSha256` 是否非空（= runner 探测到 Mach-O）。
    /// 单独存一个布尔而不是让调用方去碰 RawEntry：Plan 要能脱离协议类型自证。
    pub executable_sha256_present: bool,
    /// POSIX 权限位低 9 位。来源必须与值一起看，见 [`ModeSource`]。
    pub mode: u32,
    pub mode_source: ModeSource,
}

/// 权限位的**来源**。分成两半是刻意的：保真与推断必须在输出里可区分——
/// 让用户把一棵"猜出来的权限"当成"runner 上那棵"，比拉不回来更糟（§㉞「说了但说错了」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeSource {
    /// manifest 带了 mode 字段（协议尚未提供，见 [`entry_mode`]）。
    Protocol,
    /// 协议没带，按"可执行⇒0o755 / 其余⇒0o644"推断。
    Inferred,
}

/// 一个符号链接。目标必须相对且不逃出产物根，否则 [`plan`] 拒绝它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub rel: String,
    pub target: String,
}

/// 一个目录条目（只用于建结构与权限，不参与传输比对）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dir {
    pub rel: String,
    pub mode: u32,
    pub mode_source: ModeSource,
}

/// 拉取计划。列表顺序确定（`rel` 字典序 / 目录按深度）⇒ 同样的输入必然得到同样的落盘结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// 产物根（`rel` 的第一段，如 `forge_ios.app`）。"整棵换入"时逐个 rename。
    pub roots: Vec<String>,
    pub dirs: Vec<Dir>,
    pub links: Vec<Link>,
    pub files: Vec<Leaf>,
}

/// 计划的拒绝项。**结构化**而不是拼好的字符串——调用方要逐条打印原始事实，
/// 用户才知道到底是哪一条不成立、该找谁。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    /// manifest 的 jobId 与本次 job 不一致 ⇒ 产物不是这次构建的。
    JobIdMismatch { manifest: String, expected: String },
    /// manifest 的 executionId 与快照不一致 ⇒ 同一 job 的**另一次执行**（换机重试过）。
    ExecutionIdMismatch { manifest: String, expected: String },
    /// 条目路径不在 `<stagingRoot>/<jobId>/<executionId>/` 之下。
    PathOutsideStaging { path: String },
    /// 相对路径含 `..`/`.`/空段。
    UnsafeRel { rel: String },
    /// 同一 `rel` 出现两次。
    DuplicateRel { rel: String },
    /// 符号链接目标不合法。§8.1.2：未命中 allowlist 的链接类型**默认拒绝**。
    SymlinkRejected { rel: String, target: String },
    /// 某个产物根是目录，但整份清单里**没有它任何一个后代**。
    /// 🔴 这条挡的是"清单只收了顶层目录、没收目录内叶子"那种形态——旧版 runner 正是这样
    /// （子项算完 tree hash 就丢）。那种 manifest 是自洽的（目录有自己的 treeSha256），
    /// 但按它重建只会得到一棵**空目录树**，而拉取过程一步都不报错：`✓ 产物已拉回 0 文件`。
    /// 这就是本仓库最怕的形状——做错了但现象跟做对了一模一样。
    /// 判据刻意不看 hash 算法（不必复刻 runner 的 dir tree hash 公式），只看"有没有后代"：
    /// 空的 `.app` 不可能是可用产物，而**合法的空子目录**（如空 PlugIns）仍然允许——
    /// 它所在的那个根有别的叶子，不会被这条误伤。
    /// `scope` 带上 runner 侧那棵 staging 目录的确切路径：报错必须给出**能分辨原因的那条命令**，
    /// 而不是只给一个原因猜测（见 Display 实现）。
    DirRootWithoutLeaves { rel: String, scope: String },
    /// 清单把一条叶子声明成 Mach-O（带 `executableSha256` 或 `architectures`），但 `sizeBytes` 是 0。
    ///
    /// 🔴 这是**清单自相矛盾**，不是"产物可能有问题"：0 字节里放不下 Mach-O 头（magic 就要 4 字节），
    /// 所以"是空文件"与"探测到架构切片"两个断言不可能同时为真。归属在 runner 收集侧或构建侧，
    /// 与 `DirRootWithoutLeaves` 那类"缺叶子"不同——这里叶子齐、hash 对、尺寸一致，
    /// 唯独内容不可能是可执行文件。native-wrapper-dev 2026-09-04 指出：**0 字节产物能过掉
    /// "根有没有后代叶子"这条判据**（路径在、清单里有、sha 算得出、下载成功），
    /// 不挡就会"拉回一个装不上的 .app"并打印成功。
    ZeroByteMachO { rel: String, archs: Vec<String> },
    /// file 条目的 `treeSha256` 为空 ⇒ 这个叶子没有内容校验依据。协议里该字段只为
    /// dir/symlink 而 nullable，对 file 为空就是契约被破坏——只能拒，不能"跳过校验照样落盘"。
    FileWithoutContentHash { rel: String },
    /// `relativePath` 与 `path` 去掉 staging scope 前缀后的结果不一致。
    /// 两个字段必须互相印证：只信 `relativePath` 会开出一个后门——runner 只要把 `path` 写成
    /// scope 内、`relativePath` 写成 `../../etc`，就能让本地把文件写到产物根之外。
    RelativePathDisagrees { path: String, relative_path: String, derived: String },
    /// 产物架构切片与请求目标不符（§8.1 明列的要求，也是"假绿"最值钱的一道闸：
    /// Intel runner 产的 x86_64 `.app` 装不进 Apple Silicon 的 Simulator，而 BUILD SUCCEEDED
    /// 在两种情况下长得一模一样）。
    ArchMismatch { rel: String, expected: String, found: Vec<String> },
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::JobIdMismatch { manifest, expected } => write!(f, "manifest.jobId={manifest} 与本次 job={expected} 不一致：产物不是这次构建的"),
            Self::ExecutionIdMismatch { manifest, expected } => write!(f, "manifest.executionId={manifest} 与本次 executionId={expected} 不一致：这是同一 job 的另一次执行"),
            Self::PathOutsideStaging { path } => write!(f, "产物路径不在 execution-scoped staging 前缀下：{path}"),
            Self::UnsafeRel { rel } => write!(f, "产物相对路径不合法（绝对 / 含 .. 或 . / 空段）：{rel}"),
            Self::DuplicateRel { rel } => write!(f, "同一相对路径出现多次，无法确定以哪条为准：{rel}"),
            Self::SymlinkRejected { rel, target } => write!(f, "符号链接目标被拒绝（必须相对、且不得逃出产物根）：{rel} -> {target}"),
            Self::DirRootWithoutLeaves { rel, scope } => write!(
                f,
                "产物根 {rel} 是目录，但清单里没有任何后代叶子 ⇒ 照它重建只会得到一棵空目录树，故拒绝拉取。\n      原因有两类，client 侧无从分辨，请跑：ls -R '{scope}'\n      · 那边【也是空的】⇒ 构建产物本身为空（xcodebuild 成功但 .app 空壳）——该在 runner/wrapper 侧断言非空，不是 manifest 问题；\n      · 那边【有文件】⇒ manifest 没有递归发射叶子（旧 runner，或 runner 侧收集缺陷）。"
            ),
            Self::ZeroByteMachO { rel, archs } => write!(f, "产物 {rel} 被清单声明为可执行（架构切片 {archs:?}）但 sizeBytes=0 ⇒ 清单自相矛盾：0 字节放不下 Mach-O 头。拒绝拉取（归属：runner 收集侧或构建侧，不是网络）"),
            Self::FileWithoutContentHash { rel } => write!(f, "{rel} 是文件但 manifest 没给内容 hash（treeSha256 为空）⇒ 无法校验，拒绝落盘"),
            Self::RelativePathDisagrees { path, relative_path, derived } => write!(f, "manifest 自相矛盾：relativePath={relative_path} 与 path={path} 去掉 scope 前缀得到的 {derived} 不一致"),
            Self::ArchMismatch { rel, expected, found } => write!(f, "产物 {rel} 的架构切片 {found:?} 不含本次目标要求的 {expected}"),
        }
    }
}

/// 构造计划需要的"这次构建到底是什么"。全部来自 manager 快照，不接受任何本地推断——
/// sha256 只证明传输一致、证明不了来源（§8.1），所以来源必须由这几个字段单独成立。
#[derive(Debug, Clone, Copy)]
pub struct Provenance<'a> {
    pub job_id: &'a str,
    pub execution_id: &'a str,
    pub staging_root: &'a str,
    /// 期望架构切片；None = 该 target 不检查。
    pub expected_arch: Option<&'a str>,
}

/// 从协议 manifest 构造拉取计划。有任何一条不成立就返回**全部**拒绝项——返回第一条会让用户
/// 改一个撞一个，一轮下来才能看清"到底缺什么"。
pub fn plan(manifest: &RawManifest, prov: &Provenance) -> Result<Plan, Vec<Reject>> {
    let mut rejects = Vec::new();

    if manifest.job_id.as_str() != prov.job_id {
        rejects.push(Reject::JobIdMismatch { manifest: manifest.job_id.to_string(), expected: prov.job_id.to_string() });
    }
    if manifest.execution_id.as_str() != prov.execution_id {
        rejects.push(Reject::ExecutionIdMismatch { manifest: manifest.execution_id.to_string(), expected: prov.execution_id.to_string() });
    }

    // scope 前缀手工按 '/' 拼，不用 `Path::join`：产物路径是 **runner 那台机器**上的路径，
    // 而本 client 将来可能跑在 Windows 上，用本地路径语义去切远端路径会切错。
    // trim 掉末尾 '/' 是必须的：stagingRoot 带尾斜杠会让所有 strip 都失败，现象是
    // "每条路径都越界"——一个配置写法问题伪装成安全拒绝。
    let root = prov.staging_root.trim_end_matches('/');
    let scope = format!("{root}/{}/{}", prov.job_id, prov.execution_id);

    let mut files: BTreeMap<String, Leaf> = BTreeMap::new();
    let mut links: BTreeMap<String, Link> = BTreeMap::new();
    let mut dirs: BTreeMap<String, Dir> = BTreeMap::new();
    let mut roots: Vec<String> = Vec::new();

    for entry in &manifest.artifacts {
        // 🔴 判定顺序是刻意的：**path 必须在 staging scope 内**这条先成立，`relativePath`
        // 才有资格说话。反过来（只看 relativePath）等于给 runner 一个后门——把 path 写成
        // scope 内、relativePath 写成 `../../etc/passwd`，本地就会把"校验通过"的内容写到
        // 产物根之外。两者不一致 ⇒ 契约被破坏，直接拒。
        let derived = rel_path(entry.path.as_str(), &scope);
        let declared = entry.relative_path.as_ref().map(|r| r.to_string());
        let rel = match (&derived, &declared) {
            (Some(derived), Some(declared)) if declared == derived => declared.clone(),
            (Some(derived), Some(declared)) => {
                rejects.push(Reject::RelativePathDisagrees { path: entry.path.to_string(), relative_path: declared.clone(), derived: derived.clone() });
                continue;
            }
            // 老 runner（协议还没带 relativePath）：从 path 推导仍然可用。
            //
            // 🔴 为什么 `mode` 缺失只是"标注为推断"、而 `relativePath` 缺失却允许推导——
            // 两个可缺字段处理不同，理由要留在这儿，否则下一个人会把它们改成一样：
            // `mode` 的真实来源**只有 runner 那台机器**（本地无从得知），所以只能用"标注"
            // 来承认不知道；而 `relativePath` 的来源就是 `path` + staging 前缀，那份 path
            // 是 manager 落库前逐项校验过的（`assertManifestBindsToExecution`）——推导不是
            // 猜，是换一个同样可信的来源算同一个值。唯一要防的是"反过来只信 relativePath"，
            // 那已由上面的 path∈scope 先成立 + RelativePathDisagrees 堵死。（artifact-runner-dev 2026-09-04 确认）
            (Some(derived), None) => derived.clone(),
            (None, declared) => {
                let _ = declared; // 有 relativePath 也不能救一个 scope 外的 path（见上）。
                rejects.push(Reject::PathOutsideStaging { path: entry.path.to_string() });
                continue;
            }
        };
        if let Err(reject) = check_rel(&rel) {
            rejects.push(reject);
            continue;
        }
        let top = rel.split('/').next().unwrap_or_default();
        if !roots.iter().any(|r| r == top) {
            roots.push(top.to_string());
        }

        match entry.type_ {
            RawEntryType::File => {
                let Some(sha) = entry.tree_sha256.as_ref().map(|s| s.to_string()) else {
                    rejects.push(Reject::FileWithoutContentHash { rel });
                    continue;
                };
                if let Some(archs) = entry.architectures.as_ref()
                    && let Some(expected) = prov.expected_arch
                    && !archs.iter().any(|a| arch_as_str(a) == expected)
                {
                    rejects.push(Reject::ArchMismatch { rel, expected: expected.to_string(), found: archs.iter().map(|a| arch_as_str(a).to_string()).collect() });
                    continue;
                }
                // 🔴 "声明为 Mach-O"与"0 字节"不可能同时为真（见 Reject::ZeroByteMachO）。
                // 只在这一条里判"能不能是产物"，其余 0 字节文件**不拒**：bundle 里空资源文件
                // 罕见但合法，client 没有"这个文件该不该为空"的语义来源——那是构建端的知识。
                if entry.size_bytes.unwrap_or(0) == 0
                    && (entry.executable_sha256.is_some() || entry.architectures.is_some())
                {
                    let archs = entry.architectures.as_ref().map(|a| a.iter().map(|x| arch_as_str(x).to_string()).collect()).unwrap_or_default();
                    rejects.push(Reject::ZeroByteMachO { rel: rel.clone(), archs });
                    continue;
                }
                let (mode, mode_source) = entry_mode(entry);
                let leaf = Leaf {
                    rel: rel.clone(),
                    sha256: sha,
                    size_bytes: entry.size_bytes.unwrap_or(0),
                    executable_sha256_present: entry.executable_sha256.is_some(),
                    mode,
                    mode_source,
                };
                if files.insert(rel.clone(), leaf).is_some() {
                    rejects.push(Reject::DuplicateRel { rel });
                }
            }
            RawEntryType::Dir => {
                let (mode, mode_source) = dir_mode(entry);
                if dirs.insert(rel.clone(), Dir { rel: rel.clone(), mode, mode_source }).is_some() {
                    rejects.push(Reject::DuplicateRel { rel });
                }
            }
            RawEntryType::Symlink => {
                let target = entry.symlink_target.as_ref().map(|t| t.to_string());
                match target {
                    Some(target) if is_safe_symlink(&rel, &target) => {
                        if links.insert(rel.clone(), Link { rel: rel.clone(), target }).is_some() {
                            rejects.push(Reject::DuplicateRel { rel });
                        }
                    }
                    Some(target) => rejects.push(Reject::SymlinkRejected { rel, target }),
                    None => rejects.push(Reject::SymlinkRejected { rel, target: "(协议里 symlinkTarget 为 null)".to_string() }),
                }
            }
        }
    }

    // 🔴 见 Reject::DirRootWithoutLeaves：没有这条，"清单缺叶子"会伪装成一次成功拉取。
    {
        let mut leaves_per_root: BTreeMap<&str, usize> = BTreeMap::new();
        for rel in files.keys().chain(links.keys()) {
            if let Some(top) = rel.split('/').next() {
                *leaves_per_root.entry(top).or_insert(0) += 1;
            }
        }
        for dir in dirs.values() {
            let is_root = !dir.rel.contains('/');
            if is_root && leaves_per_root.get(dir.rel.as_str()).copied().unwrap_or(0) == 0 {
                rejects.push(Reject::DirRootWithoutLeaves { rel: dir.rel.clone(), scope: scope.clone() });
            }
        }
    }

    if !rejects.is_empty() {
        return Err(rejects);
    }

    roots.sort();
    let mut plan = Plan { roots, dirs: dirs.into_values().collect(), links: links.into_values().collect(), files: files.into_values().collect() };
    // 父目录必须先于子文件存在：按深度排序，同深度按字典序（结果确定 ⇒ 可复现）。
    plan.dirs.sort_by(|a, b| a.rel.split('/').count().cmp(&b.rel.split('/').count()).then_with(|| a.rel.cmp(&b.rel)));
    Ok(plan)
}

/// `entry.path` 相对 scope 的路径；不在 scope 内返回 None（fail-closed）。
fn rel_path(path: &str, scope: &str) -> Option<String> {
    let rest = path.strip_prefix(scope)?.strip_prefix('/')?;
    (!rest.is_empty()).then(|| rest.to_string())
}

fn check_rel(rel: &str) -> Result<(), Reject> {
    for seg in rel.split('/') {
        // 空段（含尾斜杠）、'.'、'..' 全拒：任何一个都可能让落盘跑到产物根之外。
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(Reject::UnsafeRel { rel: rel.to_string() });
        }
    }
    Ok(())
}

/// symlink 目标必须相对，且解析后仍落在**该链接所属的产物根**之内。
fn is_safe_symlink(rel: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') {
        return false;
    }
    let root = rel.split('/').next().unwrap_or_default();
    let parent = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let mut stack: Vec<&str> = parent.split('/').filter(|s| !s.is_empty() && *s != ".." && *s != ".").collect();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack.first().copied() == Some(root)
}

/// 协议权限位（`nativeArtifactEntry.mode`，2026-09-04 由 runner 侧补上）。
///
/// `mode` 是 `nullish` + `i64`：① 缺席（老 runner）退化成 [`ModeSource::Inferred`]，
/// ② 超出 `posixMode` 声明的 0~0o777 ⇒ **拒绝而不是 `& 0o777` 截断**——截断会把一个
/// 带 setuid/sticky 的条目洗成"看起来正常"的权限位，正是"错了但什么都不响"。
/// 越界值在这里返回 None，由调用方按"没有可信权限位"处理并如实标注来源。
fn protocol_mode(entry: &RawEntry) -> Option<u32> {
    match entry.mode {
        None => None,
        Some(raw) if !(0..=0o777).contains(&raw) => None,
        Some(raw) => Some(raw as u32),
    }
}

fn entry_mode(entry: &RawEntry) -> (u32, ModeSource) {
    match protocol_mode(entry) {
        Some(mode) => (mode, ModeSource::Protocol),
        None => (if entry.executable_sha256.is_some() { 0o755 } else { 0o644 }, ModeSource::Inferred),
    }
}

fn dir_mode(entry: &RawEntry) -> (u32, ModeSource) {
    match protocol_mode(entry) {
        Some(mode) => (mode, ModeSource::Protocol),
        None => (0o755, ModeSource::Inferred),
    }
}

/// 整棵产物树里**没有任何被识别为 Mach-O 的叶子**时给出产物根名。
///
/// 🔴 这是 native-wrapper-dev 2026-09-04 指出的一格真空：`ArchMismatch` 写作
/// `if let Some(archs) = entry.architectures` ⇒ `architectures` 为 null 时**整条判断被跳过**
/// （不是"放行错误切片"，是**根本没看**）。而 runner 只在 `macho_architectures()` 返回非空时
/// 才填这个字段（`exec/native_artifact.rs:211-213`），所以"被 `CFBundleExecutable` 指着的那个
/// 文件其实不是 Mach-O（一段 shell 脚本 / 截断的输出）"能同时满足：构建成功、清单合法、
/// 我的 0 字节自相矛盾检查不成立（它需要非 null 的 arch/execSha）、拉取一路顺利。
///
/// 🔴 两个边界（native-wrapper-dev 读码提出、我执行复现，两者在修好前都是红的）：
/// - **file 型根不适用**：`.ipa` 是单个 file 根，zip 容器里没有可探测的 Mach-O 叶子是**常态**。
///   早期版本对一份完全正常的 .ipa 每次误报（实测 `Some("acme_iOS.ipa")`）。
/// - **不能整体 any()**：两根 `good.app`（有二进制）+ `bad.app`（全是文本）时，全 plan 一次
///   `any()` 判"没有异常"，把 bad.app 放过去（实测 `None`）。⇒ 逐根判定。
///
/// 判"是不是目录型根"用"有没有任何东西在它下面"，不依赖 dir 条目本身存在——清单少收一条
/// 目录条目时这个判据仍然正确。
///
/// ⇒ 这里做**披露不做拒绝**。拒绝在这格上是错的：`architectures` 为 null 也可能是 runner
/// 读文件异常之类的上游问题，把"产物可疑"升级成"拉取失败"会做成一类新的不可用；
/// 真正该封死它的位置在**构建端**（`lipo -archs` 对非 Mach-O 直接失败，同时覆盖"错切片"
/// 与"压根不是 Mach-O"两格），已由 wrapper 侧推进。这条披露的价值是：在构建端那道闸落地之前，
/// 用户至少看得见"拉回来的 .app 里没有一个可执行二进制"，而不是装不上再回头猜。
pub fn bundle_without_any_macho(plan: &Plan) -> Vec<String> {
    let mut out = Vec::new();
    for root in &plan.roots {
        let prefix = format!("{root}/");
        let has_children = plan.files.iter().any(|f| f.rel.starts_with(&prefix))
            || plan.dirs.iter().any(|d| d.rel.starts_with(&prefix))
            || plan.links.iter().any(|l| l.rel.starts_with(&prefix));
        if !has_children {
            continue; // file 型根（.ipa 之类），本判据不适用
        }
        if !plan.files.iter().any(|f| f.rel.starts_with(&prefix) && f.executable_sha256_present) {
            out.push(root.clone());
        }
    }
    out
}

/// 0 字节叶子条数。client **没有**"这个文件该不该为空"的语义来源（bundle 里的空资源文件罕见
/// 但合法），所以不拒；但装不上时"产物里有 N 个空文件"是用户唯一能自己看到的线索 ⇒ 报出来。
pub fn count_zero_byte_leaves(plan: &Plan) -> usize {
    plan.files.iter().filter(|f| f.size_bytes == 0).count()
}

/// 有 mode 越界/缺失的条目数——调用方要在结果里报出来，不能只在内部知道。
pub fn count_inferred_modes(plan: &Plan) -> usize {
    plan.files.iter().filter(|f| f.mode_source == ModeSource::Inferred).count()
        + plan.dirs.iter().filter(|d| d.mode_source == ModeSource::Inferred).count()
}

/// 一个叶子的字节来源。抽象成 trait 有两个用处：① 端点契约还没跟 artifact-runner-dev 定稿
/// （逐叶子 URL vs tar 打包），换实现不动引擎；② 测试能喂本地文件，把"hash 不符必须拒绝"
/// "断连要重试"这些**真实路径**跑起来，而不是只测纯函数。
#[async_trait]
pub trait LeafFetcher: Send + Sync {
    /// 取 `rel` 这个叶子的完整字节。实现方不必自己校验 hash——引擎一定校验。
    async fn fetch(&self, rel: &str) -> Result<Vec<u8>>;
}

/// 一次拉取的原始统计。打印用，不折算成一句"拉取成功"。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PullStats {
    pub files_total: usize,
    pub files_downloaded: usize,
    pub files_reused: usize,
    pub bytes_downloaded: u64,
    pub links: usize,
    pub dirs: usize,
}

/// 走 runner HTTP 数据面的叶子来源（`RunnerClient::fetch_native_leaf`）。
///
/// ⚠️ **当前只覆盖"HTTP 直连 `runner.httpUrl`"这一条路**，没接 iroh/relay（`RunnerTransport`
/// 上还没有"任意 GET"这个操作）。后果是具体可见的：client 与 runner 不在同一可达网段时
/// （WiFi 开发机 → 有线网 runner 这种），这一步会连不上并**明确报错**，不是静默换路。
/// 抽象成 [`LeafFetcher`] 就是为了让接 iroh 时只加一个实现、不动引擎。
pub struct HttpLeafFetcher {
    client: crate::api::RunnerClient,
    job_id: String,
    execution_id: String,
    job_secret: String,
}

impl HttpLeafFetcher {
    pub fn new(base_url: &str, job_id: impl Into<String>, execution_id: impl Into<String>, job_secret: impl Into<String>) -> Self {
        Self { client: crate::api::RunnerClient::new(base_url), job_id: job_id.into(), execution_id: execution_id.into(), job_secret: job_secret.into() }
    }
}

#[async_trait]
impl LeafFetcher for HttpLeafFetcher {
    async fn fetch(&self, rel: &str) -> Result<Vec<u8>> {
        match self.client.fetch_native_leaf(&self.job_id, &self.execution_id, &self.job_secret, rel).await? {
            Ok(bytes) => Ok(bytes),
            // runner 的 4xx 是它对"这次请求"给出的确定判断 ⇒ 打成不重试，别白等三轮退避。
            Err(rejected) => Err(anyhow::Error::from(NonRetryable::new(FailKind::Refused, format!("runner 拒绝叶子 {rel} 的拉取: {rejected}")))),
        }
    }
}

/// 按计划在 `dest` 下重建产物：内容寻址缓存 → 临时树组装 → 逐根 rename 换入 → 清理。
///
/// 任何一步失败：临时树整个丢掉、**不动** `dest` 里已有的产物，然后向上抛错（说明是哪个 `rel`）。
pub async fn assemble(plan: &Plan, fetch: &dyn LeafFetcher, cache_dir: &Path, dest: &Path, tag: &str) -> Result<PullStats> {
    let incoming = dest.join(format!(".forge-incoming-{tag}"));
    let result = assemble_inner(plan, fetch, cache_dir, dest, tag, &incoming).await;
    if result.is_err() {
        // 🔴 失败也必须清掉自己的临时树。只靠"下次入口先清扫"不够：残留会被 `dest` 的遍历
        // 看见（`.forge-*` 不是产物但躺在产物目录里），而且上一次失败的原因可能正是磁盘满，
        // 留着它等于把一次失败变成永久失败（runner 侧 b7762a5 的 ENOTEMPTY 就是这个形状）。
        if let Err(err) = tokio::fs::remove_dir_all(incoming).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("⚠ 拉取失败后清理临时树也失败了（残留会在下次拉取时被清扫）: {err}");
        }
    }
    result
}

async fn assemble_inner(plan: &Plan, fetch: &dyn LeafFetcher, cache_dir: &Path, dest: &Path, tag: &str, incoming: &Path) -> Result<PullStats> {
    // ⓪ 先清扫自己上次没清掉的残留（双保险，见模块头 `b7762a5` 那条）。
    clean_dir(incoming).await.with_context(|| format!("清扫上一次残留的临时树失败（它会与本次拉取混在一起）：{}", incoming.display()))?;
    tokio::fs::create_dir_all(&incoming).await.with_context(|| format!("创建临时组装目录失败：{}", incoming.display()))?;
    if let Err(err) = tokio::fs::create_dir_all(cache_dir).await {
        return Err(anyhow::Error::new(err).context(format!("创建产物缓存目录失败：{}", cache_dir.display())));
    }

    let mut stats = PullStats { files_total: plan.files.len(), links: plan.links.len(), dirs: plan.dirs.len(), ..Default::default() };

    for dir in &plan.dirs {
        let at = incoming.join(&dir.rel);
        tokio::fs::create_dir_all(&at).await.with_context(|| format!("建产物目录失败：{}", dir.rel))?;
        set_mode(&at, dir.mode);
    }

    for file in &plan.files {
        let at = incoming.join(&file.rel);
        if let Some(parent) = at.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| format!("建产物父目录失败：{}", file.rel))?;
        }
        let blob = cache_dir.join(&file.sha256);
        if blob_is_intact(&blob, &file.sha256).await {
            // 复用：硬链接零拷贝；跨设备失败退化成 copy。
            link_or_copy(&blob, &at).await.with_context(|| format!("复用缓存内容失败：{}", file.rel))?;
            set_mode(&at, file.mode);
            stats.files_reused += 1;
            continue;
        }
        let bytes = fetch_with_retry(fetch, &file.rel).await.with_context(|| format!("拉取产物叶子失败：{}", file.rel))?;
        let got = sha256_hex(&bytes);
        if got != file.sha256 {
            // 🔴 内容 ≠ 声明的 hash：确定性失败，重试也不会变好，且**绝不能**继续落盘。
            // 只 warn 一句就往下走，就是"sha256 ✓ 但其实每次白传"那类事故的入口。
            return Err(anyhow::Error::from(NonRetryable::integrity(format!("产物内容 hash 与 manifest 不符，拒绝落盘：{}（manifest 声明 {}，实收 {got}）", file.rel, file.sha256))));
        }
        if bytes.len() as u64 != file.size_bytes {
            return Err(anyhow::Error::from(NonRetryable::integrity(format!("产物大小与 manifest 不符，拒绝落盘：{}（声明 {} 字节，实收 {} 字节）", file.rel, file.size_bytes, bytes.len()))));
        }
        // 先落缓存（原子），再从内存写组装区：缓存永远只存"校验过的字节"。
        write_atomically(&blob, &bytes).await.with_context(|| format!("写产物缓存失败：{}", file.rel))?;
        tokio::fs::write(&at, &bytes).await.with_context(|| format!("写产物叶子失败：{}", file.rel))?;
        set_mode(&at, file.mode);
        stats.files_downloaded += 1;
        stats.bytes_downloaded += bytes.len() as u64;
    }

    for link in &plan.links {
        let at = incoming.join(&link.rel);
        if let Some(parent) = at.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        // 已存在（同名复用）时先删——同一次拉取里不该有，但上一次残留的临时树已清，这里
        // 只可能是协议把同一路径给了两条；那种情况在 plan() 就被 DuplicateRel 拦了。
        std::os::unix::fs::symlink(&link.target, &at).with_context(|| format!("建符号链接失败：{} -> {}", link.rel, link.target))?;
    }

    // ③ 换入。旧的同名产物**先挪开、不删**，全部换入成功后再删——中途失败原样放回，
    //    绝不做"删了再写"这种失败即丢数据的动作。
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new(); // (stale, dest_root)
    for result_root in &plan.roots {
        let from = incoming.join(result_root);
        if !from.exists() {
            rollback(&mut moved);
            // 计划里有根、组装区里却没有 ⇒ 计划与实现不一致。宁可放弃换入，也不留半棵树。
            return Err(anyhow::Error::from(NonRetryable::integrity(format!("内部不一致：计划里的产物根 {result_root} 没被组装出来，拒绝换入以免留下半棵树"))));
        }
        let to = dest.join(result_root);
        // 只在确实存在同名旧产物时才挪开；stale 为 None 意味着 to 不存在。
        let stale = to.exists().then(|| dest.join(format!(".forge-stale-{tag}-{}", sanitize(result_root))));
        if let Some(old) = &stale {
            std::fs::rename(&to, old).with_context(|| format!("挪开旧产物失败：{}", to.display()))?;
        }
        if let Err(err) = std::fs::rename(&from, &to) {
            if let Some(old) = &stale {
                let _ = std::fs::rename(old, &to);
            }
            rollback(&mut moved);
            return Err(anyhow::Error::new(err).context(format!("产物换入失败（本地保持原样）：{}", to.display())));
        }
        if let Some(old) = stale {
            moved.push((old, to));
        }
    }

    // ④ 换入已全部成功，此时删旧产物才是安全的。
    for (old, _) in &moved {
        if let Err(err) = tokio::fs::remove_dir_all(old).await {
            eprintln!("⚠ 旧产物清理失败（不影响本次拉取结果）: {err}");
        }
    }
    clean_dir(incoming).await.ok();
    Ok(stats)
}

/// 回滚：把已经换入的新产物删掉、把挪开的旧产物放回。顺序无关（每个根独立）。
fn rollback(moved: &mut Vec<(PathBuf, PathBuf)>) {
    while let Some((old, new)) = moved.pop() {
        // 新写的那棵是**本次**产物，删它不丢用户数据；旧的一直在 old 里，放回即可。
        let _ = std::fs::remove_dir_all(&new);
        let _ = std::fs::rename(&old, &new);
    }
}

/// 带退避的重试。只对**没打标记**的失败重试；`NonRetryable` 立即上抛——
/// 内容不符重试必定再败，重试它等于把一次真实缺陷洗成"偶发网络问题"。
async fn fetch_with_retry(fetch: &dyn LeafFetcher, rel: &str) -> Result<Vec<u8>> {
    const ATTEMPTS: usize = 3;
    let mut last: Option<anyhow::Error> = None;
    for attempt in 0..ATTEMPTS {
        match fetch.fetch(rel).await {
            Ok(bytes) => return Ok(bytes),
            Err(err) => {
                if NonRetryable::kind_of(&err).is_some() {
                    // 确定性失败：一次就报，绝不重试（重试它等于把真实缺陷洗成"偶发网络问题"）。
                    return Err(err);
                }
                last = Some(err);
                if attempt + 1 < ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(50_u64 << attempt)).await;
                }
            }
        }
    }
    Err(last.expect("ATTEMPTS >= 1，循环体必然至少赋值一次")
        .context(format!("叶子 {rel} 连续 {ATTEMPTS} 次拉取失败（已退避重试）")))
}

/// 失败的**种类**——决定"下一步该做什么"，不靠匹配错误字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    /// 内容/大小与 manifest 不符：确定性失败，重试必定再败 ⇒ 该找 runner/构建，别重试。
    Integrity,
    /// runner 给出结构化拒绝（401 密钥不对 / 404 这条叶子不在本次 execution 的清单里 /
    /// 产物已回收）：同样是确定性答案，重试三次只是白等三轮退避。
    Refused,
    /// 传输层失败（连不上、流中断、5xx）：暂时性，值得退避重试。
    Transport,
    /// 前置条件不齐（manager 没回 manifest / 快照缺 executionId / 缺 runner 地址）。
    /// 单独一类是因为它的文案既不能说"重试会好"（终端态不会变），也不能说"内容校验不通过"
    /// （没那回事）——把三种下一步矛盾的失败并成一句，用户就会照着错的指引做（§㉞）。
    Blocked,
}

/// 确定性失败的标记类型。`fetch_with_retry` 认它决定**不重试**。
///
/// 为什么只给确定性失败打标记、而不是给"要重试的"打标记：两种错误共用一个类型时，唯一
/// 保守的做法是全都不重试，那会把一次真实的网络抖动也变成硬失败（用户体感"产物拉不回来"）。
#[derive(Debug)]
pub struct NonRetryable {
    message: String,
    kind: FailKind,
}

impl NonRetryable {
    pub fn new(kind: FailKind, message: impl Into<String>) -> Self {
        Self { message: message.into(), kind }
    }
    pub fn integrity(message: impl Into<String>) -> Self {
        Self::new(FailKind::Integrity, message)
    }
    /// 从任意错误（含被 `Context` 包过的）里取种类。None = 不是确定性失败 ⇒ 可以重试。
    pub fn kind_of(err: &anyhow::Error) -> Option<FailKind> {
        err.downcast_ref::<Self>().map(|m| m.kind)
    }
}

impl std::fmt::Display for NonRetryable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for NonRetryable {}

/// 缓存命中判定：**必须真的算一遍 hash**。文件名是本地写的，不构成内容证据（见模块头）。
async fn blob_is_intact(blob: &Path, expected_sha: &str) -> bool {
    let Ok(bytes) = tokio::fs::read(blob).await else { return false };
    sha256_hex(&bytes) == expected_sha
}

async fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    if tokio::fs::hard_link(from, to).await.is_ok() {
        return Ok(());
    }
    tokio::fs::copy(from, to).await.map_err(anyhow::Error::from).with_context(|| format!("复制缓存内容失败：{} -> {}", from.display(), to.display()))?;
    Ok(())
}

/// 原子写缓存：先写 `.tmp` 再 rename。半截的缓存文件会以"hash 不符"的形式在**下一次**命中时
/// 暴露（`blob_is_intact` 会重算），但那时它还会被误报成"runner 传来的内容不对"——
/// 所以在这里就别产生半截文件。
async fn write_atomically(blob: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = blob.with_extension(format!("tmp-{}", nanos()));
    tokio::fs::write(&tmp, bytes).await.map_err(anyhow::Error::from).with_context(|| format!("写缓存临时文件失败：{}", tmp.display()))?;
    tokio::fs::rename(&tmp, blob).await.map_err(anyhow::Error::from).with_context(|| format!("缓存 rename 失败：{} -> {}", tmp.display(), blob.display()))?;
    Ok(())
}

async fn clean_dir(dir: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(anyhow::Error::new(err)),
    }
}

fn set_mode(at: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    // 权限位失败不改判定：内容已校验正确，权限错是本地文件系统语义问题。但**必须响**——
    // 静默失败会让人以为拿到了 runner 上的那棵树。
    if let Err(err) = std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)) {
        eprintln!("⚠ 设置权限位失败 {}（{:o}）: {err}", at.display(), mode);
    }
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect()
}

fn nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, bail};

    /// 造一条协议条目。**经由 JSON parse 进生成 DTO**（而不是手写同形 struct 再构造）：
    /// 字段名/nullable 语义一改，这里当场 parse 失败，不会留下一份"看起来对"的测试替身。
    fn entry_json(v: serde_json::Value) -> RawEntry {
        serde_json::from_value(v).expect("测试条目必须符合 nativeArtifactEntry 协议")
    }

    /// 一条 manifest 条目的可选面。**用结构体而不是 9 个位置参数**：调用点上第 8 个
    /// `Some(0o644)` 与第 9 个 `false` 完全读不出在说什么，而"哪个字段缺席"正是这些测试
    /// 的全部信息量所在。
    #[derive(Default, Clone)]
    struct EntryOpts<'a> {
        kind: &'a str,
        sha: Option<&'a str>,
        size: Option<u64>,
        exec_sha: Option<&'a str>,
        archs: Option<Vec<&'a str>>,
        link: Option<&'a str>,
        /// None ⇒ 不带 mode 字段（模拟还没提供权限位的 runner）。
        mode: Option<i64>,
        /// true ⇒ 不带 relativePath（模拟老 runner）。
        no_relative: bool,
    }

    fn entry_with(rel: &str, o: EntryOpts<'_>) -> RawEntry {
        let mut j = serde_json::json!({
            "path": format!("/srv/native/job_J/exe_E/{rel}"),
            "type": o.kind,
            "sizeBytes": o.size,
            "treeSha256": o.sha,
            "executableSha256": o.exec_sha,
            "architectures": o.archs,
            "symlinkTarget": o.link,
        });
        if !o.no_relative { j["relativePath"] = serde_json::json!(rel); }
        if let Some(mode) = o.mode { j["mode"] = serde_json::json!(mode); }
        entry_json(j)
    }

    /// 七元组旧签名的适配器：绝大多数测试只关心 type/hash/size，不需要写满选项结构。
    fn entry(rel: &str, kind: RawEntryType, sha: Option<&str>, size: Option<u64>, exec_sha: Option<&str>, archs: Option<Vec<&str>>, link: Option<&str>) -> RawEntry {
        let kind = match kind { RawEntryType::File => "file", RawEntryType::Dir => "dir", RawEntryType::Symlink => "symlink" };
        entry_with(rel, EntryOpts { kind, sha, size, exec_sha, archs, link, ..Default::default() })
    }

    fn dir_entry(rel: &str, mode: i64) -> RawEntry {
        entry_with(rel, EntryOpts { kind: "dir", mode: Some(mode), ..Default::default() })
    }

    fn manifest(entries: Vec<RawEntry>) -> RawManifest {
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "jobId": "job_J",
            "executionId": "exe_E",
            "sourceDigest": null,
            "factsHash": format!("sha256:{}", "f".repeat(64)),
            "stagingRoot": "/srv/native",
            "artifacts": entries,
        }))
        .expect("manifest 必须符合协议 schema")
    }

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SHA_C: &str = "ccccccccccccccccbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn prov<'a>(arch: Option<&'a str>) -> Provenance<'a> {
        Provenance { job_id: "job_J", execution_id: "exe_E", staging_root: "/srv/native", expected_arch: arch }
    }

    fn reject_contains(errs: &[Reject], needle: &str) -> bool {
        errs.iter().any(|e| e.to_string().contains(needle))
    }

    #[test]
    fn file_entries_become_a_deterministic_plan_with_roots() {
        let m = manifest(vec![
            entry("forge_ios.app/Info.plist", RawEntryType::File, Some(SHA_A), Some(10), None, None, None),
            entry("forge_ios.app/acme_iOS", RawEntryType::File, Some(SHA_B), Some(20), Some(SHA_B), Some(vec!["arm64"]), None),
            entry("mapping.txt", RawEntryType::File, Some(SHA_C), Some(30), None, None, None),
        ]);
        let p = plan(&m, &prov(Some("arm64"))).expect("计划应成立");
        assert_eq!(p.roots, vec!["forge_ios.app".to_string(), "mapping.txt".to_string()]);
        assert_eq!(p.files.len(), 3);
        // 可执行位从 executableSha256 推出，且明确标注为"推断"。
        let bin = p.files.iter().find(|f| f.rel.ends_with("acme_iOS")).unwrap();
        assert_eq!((bin.mode, bin.mode_source), (0o755, ModeSource::Inferred));
        let plist = p.files.iter().find(|f| f.rel.ends_with("Info.plist")).unwrap();
        assert_eq!((plist.mode, plist.mode_source), (0o644, ModeSource::Inferred));
    }

    /// 🔴 只有顶层目录、没有目录内叶子的 manifest（= 旧 runner 的形态）必须被拒。
    /// 反证：删掉这条守卫，"拉回一棵空 .app"会打印成功——正是最难发现的那类缺陷。
    #[test]
    fn a_top_level_dir_with_no_leaf_descendants_is_refused_not_pulled_as_an_empty_tree() {
        // 旧 runner 的真实形态：只有顶层目录那一条（它有自己的 treeSha256，看起来完全自洽）。
        let stale_runner = manifest(vec![dir_entry("forge_ios.app", 0o755)]);
        let errs = plan(&stale_runner, &prov(None)).expect_err("只有顶层目录、没有叶子时必须拒绝");
        assert!(reject_contains(&errs, "空目录树"), "要说明为什么会得到空树，实际: {errs:?}");
        // 🔴 光"拒绝 + 猜一个原因"不够：产物为空与 manifest 未递归发射这两类，**归属方完全不同**
        // （前者是 wrapper/xcodebuild，后者是 runner 收集逻辑），而 client 分不出来。
        // 报错必须给出能分辨的那条命令与两种结果各自的结论——否则就是把人指向错的方向（§㉞）。
        assert!(reject_contains(&errs, "ls -R"), "要给出分辨手段，实际: {errs:?}");
        assert!(reject_contains(&errs, "也是空的"), "要写明『那边也空 ⇒ 产物本身为空』这一支，实际: {errs:?}");
        assert!(reject_contains(&errs, "有文件"), "要写明『那边有文件 ⇒ manifest 未递归发射』这一支，实际: {errs:?}");
        assert!(reject_contains(&errs, "/srv/native/job_J/exe_E"), "要带上可直接粘贴的 staging 路径，实际: {errs:?}");
    }

    /// 合法的空子目录不得被误伤：它所在的根有别的叶子。
    #[test]
    fn a_legitimately_empty_subdir_inside_a_populated_bundle_still_plans() {
        let m = manifest(vec![
            dir_entry("x.app", 0o755),
            dir_entry("x.app/PlugIns", 0o755),
            entry("x.app/Info.plist", RawEntryType::File, Some(SHA_A), Some(1), None, None, None),
        ]);
        plan(&m, &prov(None)).expect("根里有叶子时，空子目录不该被拒");
    }

    /// 目录条目现在是真清单里的一等公民（runner 侧 2026-09-04 把 artifacts 改成递归全量）。
    /// 计划要能把目录带出来，且**目录的权限位取协议值**——不是"目录一律 0o755"。
    /// 反证（§㊸）：把 dir mode 写死 0o755 的实现过不去这条。
    #[test]
    fn dir_entries_carry_their_protocol_mode_instead_of_a_hardcoded_default() {
        let m = manifest(vec![
            dir_entry("forge_ios.app", 0o755),
            dir_entry("forge_ios.app/PRIVATE", 0o700),
            entry("forge_ios.app/PRIVATE/token", RawEntryType::File, Some(SHA_A), Some(1), None, None, None),
        ]);
        let p = plan(&m, &prov(None)).expect("目录清单应能成计划");
        assert_eq!(p.dirs.len(), 2);
        let private = p.dirs.iter().find(|d| d.rel.ends_with("PRIVATE")).unwrap();
        assert_eq!((private.mode, private.mode_source), (0o700, ModeSource::Protocol), "目录权限位必须是协议给的值");
    }

    /// 🔴 权限位是"从协议拿的"还是"我猜的"，必须在计划里可区分——否则用户会把一棵猜出来的
    /// 权限当成 runner 上那棵。用一个**推断规则必然猜错**的样本钉住这条：非可执行 + 0o700。
    #[test]
    fn protocol_mode_is_taken_verbatim_and_absent_mode_is_labelled_as_inferred() {
        let m = manifest(vec![
            entry_with("x.app/secrets", EntryOpts { kind: "file", sha: Some(SHA_A), size: Some(1), mode: Some(0o600), ..Default::default() }),
            entry_with("x.app/legacy", EntryOpts { kind: "file", sha: Some(SHA_B), size: Some(1), ..Default::default() }),
        ]);
        let p = plan(&m, &prov(None)).expect("计划应成立");
        let secrets = p.files.iter().find(|f| f.rel.ends_with("secrets")).unwrap();
        assert_eq!((secrets.mode, secrets.mode_source), (0o600, ModeSource::Protocol), "非可执行文件的 0o600 必须原样保留（推断会猜成 0o644）");
        let legacy = p.files.iter().find(|f| f.rel.ends_with("legacy")).unwrap();
        assert_eq!((legacy.mode, legacy.mode_source), (0o644, ModeSource::Inferred), "老 runner 没带 mode 时才算推断");
        assert_eq!(count_inferred_modes(&p), 1, "推断条数要能报给用户，实际: {p:?}");
    }

    /// mode 越界（含 setuid 位）不得被 `& 0o777` 静默截断成"看起来正常"的权限。
    #[test]
    fn an_out_of_range_mode_is_not_silently_masked_down_to_nine_bits() {
        let m = manifest(vec![entry_with("x.app/suid", EntryOpts { kind: "file", sha: Some(SHA_A), size: Some(1), exec_sha: Some(SHA_A), mode: Some(0o4755), ..Default::default() })]);
        let p = plan(&m, &prov(None)).expect("越界 mode 不该让整份 manifest 解析失败");
        let e = p.files.iter().find(|f| f.rel.ends_with("suid")).unwrap();
        // 断言的是"不许把越界值当真、也不许截断后装作保真"——标成 Protocol 就是假的来源声明。
        assert_ne!(e.mode_source, ModeSource::Protocol, "越界 mode 绝不能标成协议值（那是假的来源声明），实际: {e:?}");
        assert!(e.mode <= 0o777, "落到本地的权限位必须在 9 位之内，实际: {:o}", e.mode);
        assert_eq!(e.mode_source, ModeSource::Inferred, "越界时必须明确标成推断，实际: {e:?}");
        assert_eq!(count_inferred_modes(&p), 1);
    }

    /// `relativePath` 只是"印证"，不是"授权"：path 不在 scope 内时它救不回来；
    /// 两者不一致时直接拒。这条防的是 runner 侧一个字段写错（或恶意）就让本地写到产物根外。
    #[test]
    fn relative_path_cannot_override_the_staging_scope_check() {
        let disagree = entry_json(serde_json::json!({
            "path": "/srv/native/job_J/exe_E/x.app/a",
            "relativePath": "../../escaped",
            "type": "file", "sizeBytes": 1, "treeSha256": SHA_A, "executableSha256": null,
            "architectures": null, "symlinkTarget": null, "mode": 0o644,
        }));
        let errs = plan(&manifest(vec![disagree]), &prov(None)).expect_err("relativePath 与 path 不一致必须拒");
        assert!(reject_contains(&errs, "自相矛盾"), "实际: {errs:?}");

        let outside = RawEntry { path: "/srv/elsewhere/job_J/exe_E/x.app/a".parse().unwrap(), ..plain_leaf("x.app/a") };
        let errs = plan(&manifest(vec![outside]), &prov(None)).expect_err("scope 外的 path 必须拒");
        assert!(reject_contains(&errs, "staging 前缀"), "实际: {errs:?}");
    }

    /// 老 runner 不带 relativePath 时仍要能用（从 path 推导），但不能因此跳过 scope 校验。
    #[test]
    fn a_manifest_without_relative_path_still_plans_from_the_path() {
        let legacy = entry_with("x.app/a", EntryOpts { kind: "file", sha: Some(SHA_A), size: Some(1), mode: Some(0o644), no_relative: true, ..Default::default() });
        let p = plan(&manifest(vec![legacy]), &prov(None)).expect("缺 relativePath 不该让拉取不可用");
        assert_eq!(p.files[0].rel, "x.app/a");
    }

    #[test]
    fn provenance_mismatch_is_rejected_even_when_every_hash_is_valid() {
        // sha 全对也不能放行——"这堆字节是不是这次构建的"与"字节有没有坏"是两件事（§8.1）。
        let good = entry("a.txt", RawEntryType::File, Some(SHA_A), Some(1), None, None, None);
        // 经 JSON 改字段再重新 parse 回 DTO：比手写同形 struct 可信，因为它仍然在验证协议 schema。
        let wrong_job = {
            let mut v = serde_json::to_value(manifest(vec![good.clone()])).unwrap();
            v["jobId"] = serde_json::json!("job_OTHER");
            serde_json::from_value(v).unwrap()
        };
        let errs = plan(&wrong_job, &prov(None)).expect_err("jobId 不符必须拒");
        assert!(reject_contains(&errs, "不是这次构建的"), "实际: {errs:?}");

        let wrong_exec = {
            let mut v = serde_json::to_value(manifest(vec![good])).unwrap();
            v["executionId"] = serde_json::json!("exe_OTHER");
            serde_json::from_value(v).unwrap()
        };
        let errs = plan(&wrong_exec, &prov(None)).expect_err("executionId 不符必须拒（同一 job 的另一次执行）");
        assert!(reject_contains(&errs, "另一次执行"), "实际: {errs:?}");
    }

    #[test]
    fn wrong_arch_slice_is_rejected_and_all_rejects_are_reported_at_once() {
        let m = manifest(vec![
            entry("x.app/bin", RawEntryType::File, Some(SHA_A), Some(1), Some(SHA_A), Some(vec!["x86_64"]), None),
            // 第二条：路径越界。第三条：symlink 用绝对目标。三种不同的拒因必须同批报出。
            entry_json(serde_json::json!({"path": "/srv/elsewhere/a", "relativePath": "a", "type": "file", "sizeBytes": 1, "treeSha256": SHA_B, "executableSha256": null, "architectures": null, "symlinkTarget": null, "mode": 0o644})),
            entry("y.app/L", RawEntryType::Symlink, None, None, None, None, Some("/etc/passwd")),
        ]);
        let errs = plan(&m, &prov(Some("arm64"))).expect_err("架构越界 + 路径越界 + 恶意链接都该被拒");
        assert!(reject_contains(&errs, "架构切片"), "实际: {errs:?}");
        // 三条都得报出来，而不是只报第一条——只报第一条会让用户改一个撞一个。
        assert_eq!(errs.len(), 3, "必须一次性列出全部拒绝项，实际: {errs:?}");
        // 不检查架构时（archive 目标）x86_64 那条不该被拦——判据只在明确知道目标时生效。
        let m2 = manifest(vec![entry("x.app/bin", RawEntryType::File, Some(SHA_A), Some(1), Some(SHA_A), Some(vec!["x86_64"]), None)]);
        assert!(plan(&m2, &prov(None)).is_ok());
    }

    #[test]
    fn paths_outside_the_staging_scope_and_unsafe_rel_are_rejected() {
        let sneaky = entry_json(serde_json::json!({
            "path": "/srv/other/job_J/exe_E/passwd",
            "relativePath": "x.app/passwd",
            "type": "file", "sizeBytes": 1, "treeSha256": SHA_A,
            "executableSha256": null, "architectures": null, "symlinkTarget": null, "mode": 0o644,
        }));
        let errs = plan(&manifest(vec![sneaky]), &prov(None)).expect_err("scope 外的路径必须 fail-closed");
        assert!(reject_contains(&errs, "staging 前缀"), "实际: {errs:?}");

        // stagingRoot 带尾斜杠是写法差异，不是越界——曾经会让每条路径都伪装成安全拒绝。
        let ok = plain_leaf("a.txt");
        let trailing = {
            let mut v = serde_json::to_value(manifest(vec![ok])).unwrap();
            v["stagingRoot"] = serde_json::json!("/srv/native/");
            serde_json::from_value(v).unwrap()
        };
        plan(&trailing, &prov(None)).expect("stagingRoot 带尾斜杠不应导致全部路径被判越界");
    }

    fn plain_leaf(rel: &str) -> RawEntry {
        entry(rel, RawEntryType::File, Some(SHA_A), Some(1), None, None, None)
    }

    #[test]
    fn trailing_slash_in_staging_root_is_not_mistaken_for_scope_escape() {
        let trailing = {
            let mut v = serde_json::to_value(manifest(vec![plain_leaf("a.txt")])).unwrap();
            v["stagingRoot"] = serde_json::json!("/srv/native/");
            serde_json::from_value(v).unwrap()
        };
        plan(&trailing, &prov(None)).expect("stagingRoot 带尾斜杠不应导致全部路径被判越界");
    }

    #[test]
    fn symlinks_must_be_relative_and_stay_inside_their_artifact_root() {
        let inside = entry("x.app/Frameworks/rel", RawEntryType::Symlink, None, None, None, None, Some("../Current/foo"));
        let p = plan(&manifest(vec![inside]), &prov(None)).expect("产物根内的相对链接应通过");
        assert_eq!(p.links.len(), 1);

        for (rel, target, why) in [
            ("x.app/L", "/etc/passwd", "绝对目标"),
            ("x.app/L", "../../etc/passwd", "逃出产物根"),
            ("x.app/sub/L", "../../../etc/passwd", "从子目录逃出产物根"),
        ] {
            let errs = plan(&manifest(vec![entry(rel, RawEntryType::Symlink, None, None, None, None, Some(target))]), &prov(None))
                .expect_err(&format!("{why}的链接必须被拒"));
            assert!(reject_contains(&errs, "符号链接目标被拒绝"), "{why} 实际: {errs:?}");
        }
        // symlinkTarget 为 null（协议允许 symlink 无 treeSha256，但目标不该为空）。
        let errs = plan(&manifest(vec![entry("x.app/L", RawEntryType::Symlink, None, None, None, None, None)]), &prov(None)).expect_err("无目标的 symlink 必须拒");
        assert!(reject_contains(&errs, "符号链接目标被拒绝"), "实际: {errs:?}");
    }

    /// 🔴 **先证明洞存在**（这条在修好之前必须是红的）。native-wrapper-dev 指出：
    /// 我的"根有没有后代叶子"判据挡不住 **0 字节产物**——一个 0 字节的"主可执行文件"
    /// 是完全合法的叶子形态：路径在、清单里有、sha256 算得出、下载也成功、尺寸与声明一致。
    const EMPTY_SHA: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn a_zero_byte_leaf_declared_as_macho_is_rejected_as_a_manifest_contradiction() {
        let m = manifest(vec![entry(
            "forge_ios.app/acme_iOS",
            RawEntryType::File,
            Some(EMPTY_SHA),
            Some(0),
            Some(EMPTY_SHA),
            Some(vec!["arm64"]),
            None,
        )]);
        let errs = plan(&m, &prov(Some("arm64"))).expect_err("0 字节不可能有 Mach-O 头，清单自相矛盾必须拒");
        assert!(reject_contains(&errs, "0 字节"), "实际: {errs:?}");
    }

    /// 与上一条配对：只挡"自相矛盾"，**不挡普通空文件**。bundle 里的空资源文件合法
    /// （client 没有"该不该为空"的语义来源），误伤它就是把构建端的知识硬编到拉取端。
    /// 🔴 上面那条注释里说的"三处都漏"这一格，必须有测试钉住：全部叶子 arch 为 null 时
    /// 计划**成立**（不拒），但 `bundle_without_any_macho` 必须响。
    /// 反证：不做这条披露，"拉回一个主可执行是 shell 脚本的 .app"在输出上和成功一模一样。
    #[test]
    fn a_bundle_whose_leaves_have_no_macho_at_all_is_surfaced_not_silently_pulled() {
        let m = manifest(vec![
            dir_entry("forge_ios.app", 0o755),
            entry("forge_ios.app/acme_iOS", RawEntryType::File, Some(SHA_A), Some(4096), None, None, None),
            entry("forge_ios.app/Info.plist", RawEntryType::File, Some(SHA_B), Some(20), None, None, None),
        ]);
        let p = plan(&m, &prov(Some("arm64"))).expect("这一格不拒（拒绝会误伤上游读取异常）");
        assert_eq!(bundle_without_any_macho(&p), vec!["forge_ios.app".to_string()], "必须能报出这个可疑产物根");
        // 只要有一个叶子被识别为 Mach-O，就不该响（否则正常产物全被说成可疑）。
        let ok = manifest(vec![
            entry("forge_ios.app/acme_iOS", RawEntryType::File, Some(SHA_A), Some(4096), Some(SHA_A), Some(vec!["arm64"]), None),
        ]);
        assert!(bundle_without_any_macho(&plan(&ok, &prov(None)).unwrap()).is_empty(), "有 Mach-O 时不该误报");
    }

    /// 🔴 native-wrapper-dev 读码推出的形态，我先跑出来再决定改不改：`.ipa` 是**单个 file 型
    /// 产物根**、zip 容器里没有 Mach-O 叶子可探测 ⇒ 当前实现会对一份**完全正常的 .ipa**
    /// 打"安装/运行大概率会失败"。这条在修好之前必须是红的。
    #[test]
    fn a_single_file_root_like_ipa_must_not_be_flagged_as_missing_macho() {
        let m = manifest(vec![entry("acme_iOS.ipa", RawEntryType::File, Some(SHA_A), Some(4096), None, None, None)]);
        let p = plan(&m, &prov(None)).expect(".ipa 作为单个 file 根应成计划");
        // 先按当前 Option 形状写，目的是**跑出**误报证据（修好后换成 Vec 形状再改断言）。
        assert!(
            bundle_without_any_macho(&p).is_empty(),
            "file 型根（.ipa 之类 zip 容器）没有 Mach-O 叶子是常态，不是异常；实际报了: {:?}",
            bundle_without_any_macho(&p)
        );
    }

    /// 多根情形也不能被整体 any() 抹平：一个根有 Mach-O、另一个根没有 ⇒ 只该报后者。
    #[test]
    fn the_no_macho_check_is_per_root_not_one_global_any_over_the_whole_plan() {
        let m = manifest(vec![
            dir_entry("good.app", 0o755),
            entry("good.app/bin", RawEntryType::File, Some(SHA_A), Some(8), Some(SHA_A), Some(vec!["arm64"]), None),
            dir_entry("bad.app", 0o755),
            entry("bad.app/Info.plist", RawEntryType::File, Some(SHA_B), Some(4), None, None, None),
        ]);
        let p = plan(&m, &prov(None)).expect("计划应成立");
        assert_eq!(bundle_without_any_macho(&p), vec!["bad.app".to_string()], "必须逐根判定：只报没有 Mach-O 的那个根，实际: {:?}", bundle_without_any_macho(&p));
    }

    #[test]
    fn a_plain_zero_byte_resource_file_is_not_rejected_only_macho_claim_is() {
        let m = manifest(vec![entry("x.app/empty-resource", RawEntryType::File, Some(EMPTY_SHA), Some(0), None, None, None)]);
        let p = plan(&m, &prov(Some("arm64"))).expect("0 字节的普通资源文件不该被拒");
        assert_eq!(count_zero_byte_leaves(&p), 1, "但要能数出来，供用户看");
    }

    #[test]
    fn duplicate_rel_is_reported_not_silently_last_wins() {
        let m = manifest(vec![
            entry("x.app/a", RawEntryType::File, Some(SHA_A), Some(1), None, None, None),
            entry("x.app/a", RawEntryType::File, Some(SHA_B), Some(2), None, None, None),
        ]);
        let errs = plan(&m, &prov(None)).expect_err("同一路径两条必须拒，不能后写覆盖前写");
        assert!(reject_contains(&errs, "出现多次"), "实际: {errs:?}");
    }

    #[test]
    fn file_without_tree_hash_cannot_be_verified_so_it_is_refused() {
        let m = manifest(vec![entry("x.app/a", RawEntryType::File, None, Some(1), None, None, None)]);
        let errs = plan(&m, &prov(None)).expect_err("没有内容 hash 就无法校验，不能跳过校验落盘");
        assert!(!errs.is_empty(), "必须给出拒绝理由");
    }

    // ── assemble 的测试：用本地文件当 fetcher，把校验/重试/原子替换的真实路径跑起来 ──

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("forge-native-dir-{}-{tag}", nanos()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path { &self.0 }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// 本地文件当远端：`fail_first` 让每个 rel 的前 N 次调用报"断连"，用于验重试。
    /// 计数必须在**实例内**——放全局 static 会跨并行的测试互相污染（rel 名字是重复用的）。
    struct MapFetcher {
        leaves: std::collections::HashMap<String, Vec<u8>>,
        fail_first: usize,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        attempts: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    }

    impl MapFetcher {
        fn new(leaves: std::collections::HashMap<String, Vec<u8>>) -> Self {
            Self { leaves, fail_first: 0, calls: Default::default(), attempts: Default::default() }
        }
    }

    #[async_trait]
    impl LeafFetcher for MapFetcher {
        async fn fetch(&self, rel: &str) -> Result<Vec<u8>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let Some(bytes) = self.leaves.get(rel).cloned() else {
                bail!("测试 fetcher 没有这条叶子: {rel}");
            };
            let mut attempts = self.attempts.lock().unwrap();
            let seen = attempts.entry(rel.to_string()).or_insert(0);
            *seen += 1;
            if *seen <= self.fail_first {
                let n = *seen;
                drop(attempts);
                return Err(anyhow!("模拟断连：{rel} 第 {n} 次"));
            }
            Ok(bytes)
        }
    }

    fn leaf(rel: &str, bytes: &[u8]) -> (RawEntry, Vec<u8>) {
        (entry(rel, RawEntryType::File, Some(&sha256_hex(bytes)), Some(bytes.len() as u64), None, None, None), bytes.to_vec())
    }

    async fn plan_of(entries: Vec<RawEntry>) -> Plan {
        plan(&manifest(entries), &prov(None)).expect("计划应成立")
    }

    #[tokio::test]
    async fn assemble_rebuilds_tree_verifies_hashes_and_reports_raw_counts() {
        let dest = TempDir::new("ok");
        let cache = TempDir::new("ok-cache");
        let (e1, b1) = leaf("x.app/Info.plist", b"plist-bytes");
        let (e2, b2) = leaf("x.app/Frameworks/thing", b"thing-bytes");
        let p = plan_of(vec![e1, e2]).await;

        let mut leaves = std::collections::HashMap::new();
        leaves.insert("x.app/Info.plist".to_string(), b1.clone());
        leaves.insert("x.app/Frameworks/thing".to_string(), b2.clone());
        let fetcher = MapFetcher::new(leaves);

        let stats = assemble(&p, &fetcher, cache.path(), dest.path(), "job_J")
            .await
            .expect("拉取应成功");
        assert_eq!((stats.files_total, stats.files_downloaded, stats.files_reused), (2, 2, 0));
        assert_eq!(stats.bytes_downloaded, (b1.len() + b2.len()) as u64);
        assert_eq!(std::fs::read(dest.path().join("x.app/Info.plist")).unwrap(), b1);
        assert_eq!(std::fs::read(dest.path().join("x.app/Frameworks/thing")).unwrap(), b2);
        // 中间目录必须自动建出来（协议清单里 dir 条目缺失，落盘仍要成立）。
        assert!(dest.path().join("x.app/Frameworks").is_dir());
    }

    /// 🔴 hash 不符必须**拒绝落盘**且不保留半棵树。这是全模块最值钱的一条：
    /// "内容不对但照样返回成功"正是本仓库反复踩过的形状。
    #[tokio::test]
    async fn content_not_matching_manifest_hash_is_refused_and_nothing_is_swapped_in() {
        let dest = TempDir::new("bad");
        let cache = TempDir::new("bad-cache");
        let (e1, _) = leaf("x.app/a", b"the-real-content");
        let p = plan_of(vec![e1]).await;

        let mut leaves = std::collections::HashMap::new();
        // 同样长度、不同内容：只有真算 hash 才拦得住（比长度不够）。
        leaves.insert("x.app/a".to_string(), b"the-wrong-content!".to_vec());
        let fetcher = MapFetcher::new(leaves);

        let err = assemble(&p, &fetcher, cache.path(), dest.path(), "job_J").await.expect_err("hash 不符必须失败");
        assert!(err.to_string().contains("hash 与 manifest 不符"), "错误要说明是 hash 问题，实际: {err}");
        assert_eq!(NonRetryable::kind_of(&err), Some(FailKind::Integrity), "要能被分类成完整性失败（下一步=别重试）");
        assert!(!dest.path().join("x.app").exists(), "拒绝后本地不得出现半棵产物树，实际目录: {:?}", std::fs::read_dir(dest.path()).map(|d| d.count()));
    }

    #[tokio::test]
    async fn size_disagreement_is_also_an_integrity_refusal() {
        let dest = TempDir::new("size");
        let cache = TempDir::new("size-cache");
        let (e1, _) = leaf("x.app/a", b"0123456789");
        let p = plan_of(vec![e1]).await;
        let mut leaves = std::collections::HashMap::new();
        leaves.insert("x.app/a".to_string(), b"0".to_vec()); // 长度不符，hash 自然也不符
        let fetcher = MapFetcher::new(leaves);
        let err = assemble(&p, &fetcher, cache.path(), dest.path(), "job_J").await.expect_err("大小不符必须失败");
        assert!(err.to_string().contains("hash 与 manifest 不符") || err.to_string().contains("大小与 manifest 不符"), "实际: {err}");
    }

    /// 断连要重试；重试后成功的产物与一次就成功的完全一样。
    #[tokio::test]
    async fn transport_failure_is_retried_and_the_artifact_still_lands() {
        let dest = TempDir::new("retry");
        let cache = TempDir::new("retry-cache");
        let (e1, b1) = leaf("x.app/a", b"retry-me");
        let p = plan_of(vec![e1]).await;
        let mut leaves = std::collections::HashMap::new();
        leaves.insert("x.app/a".to_string(), b1.clone());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // fail_first=1：第一次报"断连"，第二次成功。ATTEMPTS=3 ⇒ 必须靠重试才过得去。
        let mut fetcher = MapFetcher::new(leaves);
        fetcher.fail_first = 1;
        fetcher.calls = calls.clone();
        let stats = assemble(&p, &fetcher, cache.path(), dest.path(), "job_J").await.expect("一次传输失败不该让整次拉取失败");
        assert_eq!(stats.files_downloaded, 1);
        assert_eq!(std::fs::read(dest.path().join("x.app/a")).unwrap(), b1);
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 2, "必须真的重试过，实际调用次数: {}", calls.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// 第二次拉取只传变化的叶子——"省网络"这条收益必须可被观察，否则差量是假的。
    #[tokio::test]
    async fn second_pull_reuses_unchanged_leaves_and_refetches_changed_ones() {
        let dest = TempDir::new("delta");
        let cache = TempDir::new("delta-cache");
        let (e1, b1) = leaf("x.app/unchanged", b"same-across-builds");
        let (e2, b2) = leaf("x.app/changed", b"v1");
        let p1 = plan_of(vec![e1, e2]).await;
        let mut leaves = std::collections::HashMap::new();
        leaves.insert("x.app/unchanged".to_string(), b1.clone());
        leaves.insert("x.app/changed".to_string(), b2.clone());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assemble(&p1, &MapFetcher { leaves: leaves.clone(), fail_first: 0, calls: calls.clone(), attempts: Default::default() }, cache.path(), dest.path(), "t1")
            .await
            .expect("第一次拉取");
        assert_eq!(std::fs::read(dest.path().join("x.app/changed")).unwrap(), b2);

        // 第二次：只有 changed 这个叶子内容变了（新 hash）。
        let (f1, _) = leaf("x.app/unchanged", b"same-across-builds");
        let (f2, b2b) = leaf("x.app/changed", b"v2-is-different");
        leaves.insert("x.app/changed".to_string(), b2b.clone());
        let p2 = plan_of(vec![f1, f2]).await;
        let before = calls.load(std::sync::atomic::Ordering::SeqCst);
        let stats = assemble(&p2, &MapFetcher { leaves, fail_first: 0, calls: calls.clone(), attempts: Default::default() }, cache.path(), dest.path(), "t2")
            .await
            .expect("第二次拉取");
        let fetched = calls.load(std::sync::atomic::Ordering::SeqCst) - before;
        assert_eq!(fetched, 1, "只有内容变了的叶子该被再取一次，实际取了几条: {fetched}");
        assert_eq!(stats.files_reused, 1, "未变化的叶子必须走缓存复用");
        assert_eq!(std::fs::read(dest.path().join("x.app/changed")).unwrap(), b2b, "换入后必须看到的是新版本");
    }

    /// 缓存文件被改动过（这里模拟成"名字对、内容不对"）⇒ 不得因为命中而复用错误内容。
    #[tokio::test]
    async fn a_corrupted_cache_blob_is_not_trusted_even_though_its_name_matches() {
        let dest = TempDir::new("corrupt");
        let cache = TempDir::new("corrupt-cache");
        let (e1, b1) = leaf("x.app/a", b"real-content");
        let sha = e1.tree_sha256.as_ref().unwrap().to_string();
        let p = plan_of(vec![e1]).await;
        // 预先在缓存里放一个"名字对、内容不对"的文件。
        std::fs::write(cache.path().join(&sha), b"POISONED").unwrap();
        let mut leaves = std::collections::HashMap::new();
        leaves.insert("x.app/a".to_string(), b1.clone());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut fetcher = MapFetcher::new(leaves);
        fetcher.calls = calls.clone();
        let stats = assemble(&p, &fetcher, cache.path(), dest.path(), "t")
            .await
            .expect("污染的缓存项应被重新拉取覆盖，而不是让整次拉取失败");
        assert_eq!(stats.files_reused, 0, "损坏的缓存项不得算复用");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "损坏项必须被真正重新拉取一次");
        assert_eq!(std::fs::read(dest.path().join("x.app/a")).unwrap(), b1);
    }

    /// 🔴 `HttpLeafFetcher` 的 wire 契约测试。它必须真的存在：路由、query 参数名、鉴权头
    /// 都是**跨 crate 的口头约定**（runner 侧 `api/mod.rs` 注册、`api/jobs.rs` 实现），
    /// 任何一侧改名，客户端只会收到一个 404 并把它读成"产物没了"。这条把三件事钉在一起：
    /// 请求打到 `/v1/jobs/{jobId}/executions/{executionId}/artifact-leaf`、叶子在
    /// `path` query 里（含需要转义的字符）、鉴权走 `X-Forge-Job-Secret`。
    #[tokio::test]
    async fn http_leaf_fetcher_hits_the_documented_route_with_the_job_secret_header() {
        use crate::api::test_support::spawn;
        use axum::extract::Query;
        use axum::http::HeaderMap;

        use std::sync::atomic::AtomicUsize;
        use std::sync::{Arc, Mutex};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_handler = hits.clone();
        // 记录服务器真正看到的 (path 查询参数, 密钥头)——断言要打在原始事实上，不打在结论上。
        let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let seen_for_handler = seen.clone();
        let router = axum::Router::new().route(
            "/v1/jobs/{job_id}/executions/{exec_id}/artifact-leaf",
            axum::routing::get(move |headers: HeaderMap, Query(q): Query<std::collections::HashMap<String, String>>| {
                let hits = hits_for_handler.clone();
                let seen = seen_for_handler.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    seen.lock().unwrap().push((
                        q.get("path").cloned().unwrap_or_default(),
                        headers.get("x-forge-job-secret").map(|v| v.to_str().unwrap().to_string()),
                    ));
                    let rel = q.get("path").cloned().unwrap_or_default();
                    (axum::http::StatusCode::OK, format!("bytes-of-{rel}").into_bytes())
                }
            }),
        );
        let base = spawn(router).await;
        let fetcher = HttpLeafFetcher::new(&base, "job_J", "exe_E", "secret_42");

        let bytes = fetcher.fetch("forge_ios.app/Info.plist").await.expect("叶子应取回");
        assert_eq!(bytes, b"bytes-of-forge_ios.app/Info.plist".to_vec(), "取回的必须是这条 rel 自己的内容");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "只该打一次服务器");
        assert_eq!(seen[0].0, "forge_ios.app/Info.plist", "叶子必须在 `path` 查询参数里原样送达");
        assert_eq!(seen[0].1.as_deref(), Some("secret_42"), "鉴权必须是 X-Forge-Job-Secret（不是 Bearer）");
    }

    /// runner 给出 4xx（密钥不对 / 这条叶子不在本次 execution 清单里 / 产物已回收）时，
    /// 必须打成**不重试**。白等三轮退避不只是慢：它把一次确定性拒绝伪装成"网络不稳"，
    /// 用户会去重试而不是去查为什么被拒。
    #[tokio::test]
    async fn a_runner_refusal_is_not_retried_and_is_classified_as_refused() {
        use crate::api::test_support::spawn;
        use std::sync::atomic::AtomicUsize;

        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_for_handler = hits.clone();
        let router = axum::Router::new().route(
            "/v1/jobs/{job_id}/executions/{exec_id}/artifact-leaf",
            axum::routing::get(move || {
                let hits = hits_for_handler.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({"error": "bad job secret", "code": "BAD_JOB_SECRET"})),
                    )
                }
            }),
        );
        let base = spawn(router).await;
        // 走引擎的重试路径，才能同时验到"只打一次服务器"。
        let dir = TempDir::new("refused");
        let cache = TempDir::new("refused-cache");
        let (e1, _) = leaf("x.app/a", b"whatever");
        let p = plan_of(vec![e1]).await;
        let fetcher = HttpLeafFetcher::new(&base, "job_J", "exe_E", "wrong");
        let err = assemble(&p, &fetcher, cache.path(), dir.path(), "t").await.expect_err("4xx 必须失败");
        assert_eq!(NonRetryable::kind_of(&err), Some(FailKind::Refused), "要能分类成确定性拒绝，实际: {err}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "确定性拒绝绝不能重试三轮，实际打到服务器几次: {}", hits.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn replacing_an_existing_artifact_keeps_it_available_until_the_swap_succeeds() {
        let dest = TempDir::new("replace");
        let cache = TempDir::new("replace-cache");
        let (e1, b1) = leaf("x.app/a", b"v1");
        let p1 = plan_of(vec![e1]).await;
        let mut leaves = std::collections::HashMap::new();
        leaves.insert("x.app/a".to_string(), b1.clone());
        assemble(&p1, &MapFetcher::new(leaves.clone()), cache.path(), dest.path(), "t1")
            .await
            .unwrap();

        // 第二次换入前就把 fetcher 弄成永远失败 ⇒ 旧的必须原样还在。
        let (e2, _) = leaf("x.app/a", b"v2-longer-content");
        let p2 = plan_of(vec![e2]).await;
        let broken = MapFetcher::new(std::collections::HashMap::new());
        assert!(assemble(&p2, &broken, cache.path(), dest.path(), "t2").await.is_err());
        assert_eq!(std::fs::read(dest.path().join("x.app/a")).unwrap(), b1, "失败后旧产物必须原样可读");
        // 而且不能留下 .forge-incoming-* 之类的残骸（下一次会被它绊住的教训来自 b7762a5）。
        let leftovers: Vec<_> = std::fs::read_dir(dest.path()).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with(".forge-")).collect();
        assert!(leftovers.is_empty(), "不得留下临时残骸，实际: {leftovers:?}");
    }
}
