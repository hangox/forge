//! client 侧 Pods 缓存输入发现与动态同步排除。
//!
//! 缓存 key 只取 lock 文件完整字节的 SHA-256；不扫描 Pods 聚合 hash，否则必须先把
//! 几 GB 内容读完才能知道是否可以跳过传输。`PODFILE CHECKSUM` 作为 runner 命中后
//! 的低成本二次校验值，防止错误缓存目录或 key 碰撞被当成合法命中。
//!
//! ## 🔴 key 的来源必须位于【被缓存的那个 `Pods/` 目录内部】
//!
//! 缓存条目缓存的是**某一份具体的 `Pods/` 目录内容**，所以 key 必须由「与这份 `Pods/`
//! 配套的产物」算出——否则会出现「key 说的是 flavor A 的依赖，`pods_path` 指向 flavor B
//! 的目录」这种错配，而 runner 会照着这个 key 把 A 的 `Pods/` 物化进 B 的位置，
//! **构建就会拿着不配套的依赖跑，且全程没有任何报错**。
//!
//! 满足这个条件的只有 `Pods/Manifest.lock`：它是 `pod install` **连同 `Pods/` 一起写出**的，
//! 且位于 `Pods/` 内部——它在结构上不可能与另一份 `Pods/` 配对。
//!
//! 工程根的 `Podfile.lock` **不满足**：它在 `pod install` 之后仍可能被人或脚本改写/还原。
//! 本仓库就有活例子——acme-app 的 `shell/pod_install_pure_arm_simulator.sh:88-89` 刻意把
//! pure-arm 的 lock 挪到 `.pure-arm-sim-overrides/pod-lock/`，再把 tracked `Podfile.lock`
//! 还原成 bin 版，于是「根 `Podfile.lock` = bin」而「`Pods/` = pure-arm」同时成立。
//! 用 `Podfile.lock` 当 key 时这个状态必然错配：key 说 bin、目录是 pure-arm。
//!
//! ## 唯一例外：本地根本没有 `Pods/` 目录
//!
//! 那时没有实体可被错配，因此允许退化用 `Podfile.lock` 作 key——这条路径支撑
//! 「本地不装 Pods、靠 runner 缓存物化后构建」（无需本地几 GB 依赖）。
//! ⚠️ 但 `Pods/` **存在却缺少 `Pods/Manifest.lock`** 是【中断的 `pod install` 残骸】
//! （见 `docs/verification/18`），此时不退化、不协商缓存，并给出一条**终端可见**的
//! `PodsRemnant` 信号说明原因（为什么不只打 tracing：不设 `RUST_LOG` 时 `warn!` 不上终端，
//! 见 `clientlog.rs`）：宁可这次不缓存，也不用一份来路不明的 lock 去命中另一个 flavor 的 `Pods/`。
//! 🔴 守卫是**工程级**的——工程里只要存在**任一**残骸就整体放弃，不能只挡"与当前 lock
//! 同目录"的那一个：另一个目录的 `Podfile.lock` 会绕过去，`pods_path` 又指向不存在的目录。
//!
//! 同理，**信号必须在"选中之后"生成**，并显式带上**实际选中的那一份**：候选里最浅的
//! 可能不可用（`Manifest.lock` 缺 `PODFILE CHECKSUM`、或被同目录守卫跳过），只说"已按最浅
//! 优先取最靠工程根的那份"会让用户照一个错误前提去查——「说了但说错了」比不说更危险。
//!
//! ⚠️ 因此本模块**不会**把「`pods_path` 在本地不存在」当成异常——它是上面那条
//! 「本地无 Pods」路径的正常形态；真正要防的是**选中一份与 `pods_path` 不配套的 key**。
//!
//! ### 退化路径选的是哪一份 `Podfile.lock`（有意决定，不是随机的）
//!
//! 本地没有 `Pods/` 时**没有任何本地实体**能证明用户想要哪个 flavor，所以这里只按
//! 「最浅优先」（= 离工程根最近那份，通常就是**被 git 跟踪的那份**）取，**即 flavor 取
//! 工程自己声明的那一种（acme-app 是 bin / 生产 flavor）**。
//!
//! 🔴 这意味着：**想拿到 pure-arm flavor 的 Pods，必须本地有 pure-arm 的 `Pods/`**
//! （那时走的是候选路径、key 由 `Pods/Manifest.lock` 决定，与 flavor 一致）。
//! 只跑过 `just pods-arm-sim`、之后又把 `Pods/` 删掉的人，退化路径会给他 **bin** 的 Pods——
//! 这不是 bug，是没有证据时的确定默认值；多份 `Podfile.lock` 共存时下面会打信号说明选了哪份。
//! ⚠️ 旧实现按字典序取第一个，会选中 `.pure-arm-sim-overrides/pod-lock/Podfile.lock`
//! （`.` < `P`），于是 `pods_path` 是一个**不存在**的目录——那才是 bug，且是另一种错。
//!
//! ## 🔴🔴 反向的误读同样危险：这个 key **不等于**「`Pods/` 的内容指纹」（残留风险 I5）
//!
//! 改完之后 key 来自 `Pods/Manifest.lock`，很容易被读成"key 现在等价于这份 Pods 的内容"。
//! **不是。** `Manifest.lock` 是 `Podfile.lock` 的副本，而 `Podfile.lock` 对**本地 `:path` pod
//! 记的是路径、不是内容**：
//!
//! ```text
//! Podfile.lock 里：  CCRoomSDK (from `../../CCRoomSDK_arm64_simulator`)
//!                    ↑ 这是路径字符串
//! ⇒ 两个 checkout 的 CCRoomSDK_arm64_simulator/ 内容不同，而 lock 逐字节相同
//! ⇒ 【同一个 key、不同的 Pods 内容】
//! ⇒ A 建的缓存被 B 命中 ⇒ B 拿到不配套的 Pods，而构建可能照样成功
//! ```
//!
//! ⚠️ **本模块（含修法 D）修不掉这一条**，它是另一个维度的问题：D 解决的是
//! 「key 与 `pods_path` 不同源」（结构性错配），I5 是「key 对本地路径依赖的内容没有表征能力」。
//! 🔴 暴露面不是边角：**本地 `:path` pod 恰恰就是 pure-arm flavor 用的形式**。
//! 后续方向（都未定、都比 D 贵）见 `TODO.md` 的 I5 条目；**不要因为看到 key 换成了
//! `Manifest.lock` 就以为这条已经解决了。**

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use forge_proto::pods_cache::{PodsCacheRequest, is_safe_relative_path};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

/// 一次同步发现的 Pods 输入；请求体与本地动态排除共用同一份路径/身份。
#[derive(Debug, Clone)]
pub struct PodsCacheInput {
    pub request: PodsCacheRequest,
}

/// 协商过程中的**用户可见**异常/降级，以**数据**形式返回给调用方。
///
/// 为什么不在这里直接 `eprintln!`：那样"该不该响"就无法被单测断言——
/// `gitignore_warn.rs:5-9` 已经把这个理由写清楚了（`eprintln!` 写的是进程真实 stderr，
/// 单测跑在共享的 `cargo test` 进程里，会跟并行用例的 stderr 混在一起，没有干净办法只捕获
/// 某一条 `#[test]` 的那一次调用）。判别（这里）与展示（`sync/orchestrate.rs`）分开之后，
/// "这个形态该不该产生信号"就能被普通单测钉住。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodsCacheNotice {
    /// 工程里有多个 `Pods/` 目录，已按「最浅优先」选中其中之一。
    MultiplePodsDirectories {
        candidates: Vec<String>,
        /// 真正被选中的那份（`candidates` 里第一个 `Manifest.lock` **可用**的）。
        /// 🔴 必须显式带出来：候选里**最浅的那份可能不可用**，只说"按最浅优先选的"
        /// 会让用户以为选中的是它——那是「说了但说错了」，比不说更危险（他会照着一个
        /// 错误前提去查，失败后还怀疑是自己的问题）。
        ///
        /// ⚠️ 但别高估字段的必填性：**类型只强制它【必须被写】，不强制它【必须写对】**
        /// （填成任意另一份 lock 照样编译通过）。真正让"说错选中谁"难以发生的是两处：
        /// ① `selected` 与产生 `input` 的那个 `lock_path` 是**同一个绑定**——要写错必须
        ///    显式换一个表达式；② 测试里那条 sha256 不变量断言。
        selected: String,
    },
    /// `Pods/` 存在但缺 `Manifest.lock`（`pod install` 中断的残骸）⇒ 本次不做缓存协商。
    PodsRemnant { dirs: Vec<String> },
    /// 本地无 `Pods/`、且有多份 `Podfile.lock` 参与择一 ⇒ 取最靠工程根那份，flavor 由它决定。
    MultiplePodfileLocks {
        /// 工程里**全部** `Podfile.lock`（按"最浅优先"排列）——让用户能对得上号。
        locks: Vec<String>,
        /// **没参与择一的**那些（其同目录已有 `Pods/`，不是那个 `Pods` 的配套产物）。
        /// 这一项专答用户最可能问的那句：「为什么没用我以为的那份」。
        skipped: Vec<String>,
        /// 最终选中的那份；理由同 `MultiplePodsDirectories::selected`。
        selected: String,
    },
    /// 工程里**有** Pods 产物（`Pods/` 或 `Podfile.lock`），但没有任何一份能当缓存 key 的来源
    /// ⇒ 本次不协商。
    ///
    /// 🔴 这条专治「协商被放弃、终端一个字没有」：没有它，`build_input` 里每一个
    /// `return None`（`PODFILE CHECKSUM` 缺失、路径不安全……）都是静默的——而"降级了但
    /// 什么都不响"正是本次要消灭的那一类。
    ///
    /// **反向判据**：既无 `Pods/` 也无 `Podfile.lock` 的工程（如 Android）**保持静默**——
    /// 它对 Pods 缓存一无所求，提醒只会变成噪音。
    NoUsablePodsInput {
        pods_dirs: Vec<String>,
        podfile_locks: Vec<String>,
    },
}

impl PodsCacheNotice {
    /// 终端展示文本：现象 + **用户可执行的动作**两行，形态与同一函数里既有的 git 降级提示
    /// 一致（`sync/orchestrate.rs:166-181`：先 `⚠ …` 说现象，再 `  解法：…` 说下一步）。
    pub fn render_for_terminal(&self) -> String {
        let (signal, action) = match self {
            Self::MultiplePodsDirectories {
                candidates,
                selected,
            } => (
                format!("工程里发现多个 Pods 目录：{}", candidates.join("、")),
                format!(
                    "已在【可用的候选】中按「最浅优先」选中：{selected}（其余既不会被排除、也不会被缓存）；若选中的不是你构建用的那份，请检查工程里是否有嵌套/遗留的 Pods 目录"
                ),
            ),
            Self::PodsRemnant { dirs } => (
                format!("Pods 目录缺少 Manifest.lock（pod install 中断留下的残骸）：{}", dirs.join("、")),
                "本次不做 Pods 缓存协商（退回全量同步，构建行为正确）；解法：在该工程重新执行 pod install 后再试".to_string(),
            ),
            Self::MultiplePodfileLocks {
                locks,
                skipped,
                selected,
            } => {
                let skipped_note = if skipped.is_empty() {
                    String::new()
                } else {
                    format!("；未参与择一（同目录已有 Pods/）：{}", skipped.join("、"))
                };
                (
                    format!("本地没有 Pods 目录，且有多份 Podfile.lock：{}", locks.join("、")),
                    format!(
                        "已在【可用的候选】中按「最浅优先」选中：{selected}（flavor 由它决定，acme-app 是 bin）{skipped_note}；解法：若你要的是另一种 flavor（如 pure-arm），必须本地存在对应的 Pods 目录"
                    ),
                )
            }
            Self::NoUsablePodsInput {
                pods_dirs,
                podfile_locks,
            } => {
                let mut sources: Vec<String> = Vec::new();
                if !pods_dirs.is_empty() {
                    sources.push(format!("Pods 目录 {}", pods_dirs.join("、")));
                }
                if !podfile_locks.is_empty() {
                    sources.push(format!("Podfile.lock {}", podfile_locks.join("、")));
                }
                (
                    format!(
                        "工程里有 Pods 产物（{}），但没有任何一份能作为缓存 key 的来源",
                        sources.join("；")
                    ),
                    "本次不做 Pods 缓存协商（退回全量同步，构建行为正确）；解法：在该工程重新执行 pod install，让 Pods/Manifest.lock 恢复完整".to_string(),
                )
            }
        };
        format!("⚠ {signal}\n  {action}")
    }
}

/// `discover` 的结果：找到的输入（可能没有）+ 需要告诉用户的信号。
#[derive(Debug, Clone)]
pub struct PodsCacheDiscovery {
    pub input: Option<PodsCacheInput>,
    pub notices: Vec<PodsCacheNotice>,
}

/// 在工程内寻找「要与缓存配套的那份 `Pods/`」并推导出 key。
///
/// 选取锚点是 **`Pods/` 目录本身**（而不是"某个 lock 文件"）：只要目录里有
/// `Pods/Manifest.lock` 就是候选，key 由该文件算出。这样无论工程里另外散落多少份
/// `Podfile.lock`（备份、flavor override、fastlane 临时目录……），都不可能被选中——
/// 它们不是候选，连读都不读。
///
/// 候选顺序：**越浅越优先**（工程自己的 `Pods/` 离根最近；嵌套的多为 fixture / vendored），
/// 同深度按路径字典序，保证结果确定。只有一份候选时不存在歧义，这也是真实工程的常态。
///
/// 实际 iOS 工程常把 `Pods/` 放在仓库根的 `acme_iOS/` 子目录；因此不能只检查 root，
/// 但也跳过 `.git`、`.forge`、Pods 和构建输出，避免为了找 lock 文件重新扫几 GB 依赖。
pub fn discover(project_root: &Path) -> Result<PodsCacheDiscovery> {
    let mut pods_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut remnant_pods_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut podfile_locks: BTreeSet<PathBuf> = BTreeSet::new();
    let mut notices: Vec<PodsCacheNotice> = Vec::new();

    for entry in WalkDir::new(project_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| should_visit(entry, project_root))
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::debug!(error = %err, "寻找 Pods 缓存输入时跳过不可读路径");
                continue;
            }
        };
        if entry.file_type().is_dir() {
            // `should_visit` 会阻止继续走进 Pods 大目录，但它的 Manifest.lock 正是我们要的
            // 输入；在父目录直接检查它，保持"不扫依赖内容"这条约束。
            let pods_dir = entry.path().join("Pods");
            if pods_dir.join("Manifest.lock").is_file() {
                pods_dirs.insert(pods_dir);
            } else if pods_dir.is_dir() {
                remnant_pods_dirs.insert(pods_dir);
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        // `Manifest.lock` **不在这里按文件名收**：`should_visit` 会剪掉 `Pods` 目录本身，所以
        // `Pods/Manifest.lock` 这条 entry 永远不会被 yield（符号链接形态的 `Pods` 也一样——
        // walkdir 不跟随链接下降）。真正收它的是上面目录分支里的
        // `pods_dir.join("Manifest.lock").is_file()`，那个 `is_file()` 会跟随符号链接。
        // ⚠️ 原本这里还有一条「按父目录名匹配 `Manifest.lock`」的分支，实测触发 0 次、删掉后
        // 全部测试与探针不变；留着会让注释描述一个并不存在的机制（比没有注释更坏）。
        if entry.file_name().to_str() == Some("Podfile.lock") {
            podfile_locks.insert(entry.path().to_path_buf());
        }
    }

    // 候选按「最浅优先」逐个试，**选中之后**才生成信号。理由与下面退化路径同源：
    // 最浅的那份可能因为 `Manifest.lock` 不可用而被跳过，只说"已按最浅优先择一"
    // 会让用户以为选中的是它。信号里必须带**实际选中的那份**。
    for pods_dir in by_shallowness(project_root, &pods_dirs) {
        let manifest = pods_dir.join("Manifest.lock");
        if let Some(input) = build_input(project_root, &pods_dir, &manifest) {
            tracing::debug!(
                key = %input.request.podfile_lock_sha256,
                pods_path = %input.request.pods_path,
                "Pods 缓存输入来自 Pods/Manifest.lock（与被缓存的 Pods 配套）"
            );
            if pods_dirs.len() > 1 {
                notices.push(PodsCacheNotice::MultiplePodsDirectories {
                    candidates: display_list(&pods_dirs),
                    selected: pods_dir.display().to_string(),
                });
            }
            return Ok(PodsCacheDiscovery {
                input: Some(input),
                notices,
            });
        }
    }

    // `Pods/` 在、`Manifest.lock` 不在 = 中断的 pod install 残骸。**只要工程里存在任一残骸就
    // 整体放弃协商**，不再走下面那条退化路径。
    //
    // 🔴 守卫必须是【工程级】而不是「与当前 lock 同目录」：后者会被**另一个目录**的 lock 绕过
    // ——复现形态（reviewer 探针 P1）：
    // ```text
    // acme_iOS/Pods                                   ← 空残骸（存在、无 Manifest.lock）
    // acme_iOS/Podfile.lock                           ← 被守卫挡住（同目录有 Pods）
    // acme_iOS/.pure-arm-sim-overrides/pod-lock/Podfile.lock   ← 没被挡住，于是被选中
    // ⇒ pods_path = …/.pure-arm-sim-overrides/pod-lock/Pods（不存在）⇒ 动态 exclude 是空操作
    // ⇒ 与本次要修的那个缺陷【同形】
    // ```
    // 而下面那条退化路径的**全部正当性**来自「本地根本没有 `Pods/`，没有实体可被错配」——
    // 工程里出现任何残骸，这个前提就不成立了。
    if !remnant_pods_dirs.is_empty() {
        notices.push(PodsCacheNotice::PodsRemnant {
            dirs: display_list(&remnant_pods_dirs),
        });
        return Ok(PodsCacheDiscovery {
            input: None,
            notices,
        });
    }

    let fallback_locks = by_shallowness(project_root, &podfile_locks);
    // 先跑完择一、**再**生成信号，并且信号里必须有**最终选中的那一份**（`selected`）。
    // 在选择之前用"工程里全部 `Podfile.lock`"拼一句"已按最浅优先取最靠工程根的那份"是错的：
    // 最靠根的那份可能被同目录守卫跳过（或内容不可用），用户会照一个**并不存在**的前提去查
    // ——他以为用的是根目录那份，实际用的是 `zz_other`。「说了但说错了」比不说更危险。
    let mut skipped_locks: Vec<&PathBuf> = Vec::new();
    let mut selected: Option<(&PathBuf, PodsCacheInput)> = None;
    for lock_path in &fallback_locks {
        let Some(parent) = lock_path.parent() else {
            continue;
        };
        // 该目录下**有** `Pods/`（且不是残骸——残骸已在上面整体返回）⇒ 这份 lock 不是它的
        // 配套产物，不用它顶替。
        //
        // ⚠️ 这不是防御性死代码，它有一条唯一的触发形态：`Pods/` 存在、但它的
        // `Manifest.lock` **不可用**（缺 `PODFILE CHECKSUM`）。此时上面的候选循环空手而归、
        // 残骸守卫也不触发（`Manifest.lock` 是存在的），于是走到这里——只有这条守卫能拦住
        // "拿同目录的 `Podfile.lock` 去顶替一份 `Manifest.lock` 已损坏的 `Pods/`"。
        // 承重它的测试有两条（删掉本守卫，两条都红）：
        //   · `discover_names_the_lock_it_actually_selected_when_the_shallowest_one_is_unusable`
        //   · `discover_reports_when_pods_input_is_unusable_instead_of_silently_giving_up`
        if parent.join("Pods").is_dir() {
            tracing::warn!(
                lock = %lock_path.display(),
                "该目录下已有 Pods 目录，这份 Podfile.lock 不作为缓存 key 来源（它不是该 Pods 的配套产物）"
            );
            skipped_locks.push(lock_path);
            continue;
        }
        if selected.is_none()
            && let Some(input) = build_input(project_root, &parent.join("Pods"), lock_path)
        {
            tracing::debug!(
                key = %input.request.podfile_lock_sha256,
                pods_path = %input.request.pods_path,
                lock = %lock_path.display(),
                "本地没有 Pods 目录，改用 Podfile.lock 协商缓存（命中后由 runner 物化 Pods）"
            );
            selected = Some((lock_path, input));
        }
    }

    if let Some((lock_path, input)) = selected {
        // 触发条件是「工程里有**多份** `Podfile.lock`」，而不是"有多份参与择一"：只有一份
        // 参与时用户同样可能以为用的是另一份（被 `skipped` 掉的那份），必须说清楚。
        if podfile_locks.len() > 1 {
            notices.push(PodsCacheNotice::MultiplePodfileLocks {
                locks: fallback_locks
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect(),
                skipped: skipped_locks
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect(),
                selected: lock_path.display().to_string(),
            });
        }
        return Ok(PodsCacheDiscovery {
            input: Some(input),
            notices,
        });
    }

    // 走到这里 = 工程里**有** Pods 产物，却一份都用不上。必须响一声：静默放弃协商正是本次
    // 要消灭的那一类（`build_input` 里每个 `return None` 都只写了 tracing，而不设 `RUST_LOG`
    // 时终端一无所知）。
    // 反向判据：既无 `Pods/` 也无 `Podfile.lock` 的工程（如 Android）保持静默——它对 Pods
    // 缓存一无所求，提醒只会变成噪音。
    if !pods_dirs.is_empty() || !podfile_locks.is_empty() {
        notices.push(PodsCacheNotice::NoUsablePodsInput {
            pods_dirs: display_list(&pods_dirs),
            podfile_locks: display_list(&podfile_locks),
        });
    }
    Ok(PodsCacheDiscovery {
        input: None,
        notices,
    })
}

/// `BTreeSet<PathBuf>` → 给人看的绝对路径列表（信号文本用）。
fn display_list(paths: &BTreeSet<PathBuf>) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect()
}

/// 候选排序：越浅越优先（离工程根近的才是工程自己的），同深度按路径字典序保证确定性。
fn by_shallowness(project_root: &Path, candidates: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let rank = |path: &Path| {
        let depth = path
            .strip_prefix(project_root)
            .map(|relative| relative.components().count())
            .unwrap_or(usize::MAX);
        (depth, path.to_path_buf())
    };
    let mut list: Vec<PathBuf> = candidates.iter().cloned().collect();
    list.sort_by_key(|path| rank(path));
    list
}

/// 由「一份 `Pods/` 目录」+「该目录对应的 key 来源文件」组装请求；任一前提不满足返回 `None`
/// （调用方继续试下一个候选）。不在这里做"路径必须存在"的判断——`pods_path` 指向本地不存在的
/// 目录是「本地无 Pods」那条路径的正常形态，见模块文档。
fn build_input(project_root: &Path, pods_dir: &Path, key_source: &Path) -> Option<PodsCacheInput> {
    let key_bytes = match std::fs::read(key_source) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(path = %key_source.display(), error = %err, "读取 Pod lock 文件失败，跳过该候选");
            return None;
        }
    };
    let Some(podfile_checksum) = podfile_checksum(&key_bytes) else {
        tracing::debug!(path = %key_source.display(), "Pod lock 文件没有 PODFILE CHECKSUM，跳过该候选");
        return None;
    };
    let Ok(relative_pods) = pods_dir.strip_prefix(project_root) else {
        tracing::debug!(path = %pods_dir.display(), "Pods 目录不在工程根之内，跳过该候选");
        return None;
    };
    let pods_path = path_to_wire(relative_pods);
    if !is_safe_relative_path(&pods_path) {
        tracing::warn!(path = %pods_path, "Pods 路径不是安全的相对路径，跳过该候选");
        return None;
    }
    // ⚠️ wire 字段名仍叫 `podfile_lock_sha256`（协议字段，改名要动三端），但现在它装的是
    // `Pods/Manifest.lock` 的 sha256。runner 只把它当内容寻址的目录名用，语义是"这份 Pods 的身份"。
    let key = Sha256::digest(&key_bytes);
    Some(PodsCacheInput {
        request: PodsCacheRequest {
            podfile_lock_sha256: key.iter().map(|byte| format!("{byte:02x}")).collect(),
            podfile_checksum,
            pods_path,
        },
    })
}

/// 把本次命中的 Pods 目录加入当前同步的有效 exclude；调用方仍会把原始规则 hash
/// 作为 workspace 身份，动态排除只是这次内容已由 runner 缓存提供，不改变工程配置。
pub fn append_dynamic_exclude(exclude: &mut Vec<String>, pods_path: &str) {
    let base = pods_path.trim_end_matches('/');
    for pattern in [base.to_string(), format!("{base}/**")] {
        if !exclude.iter().any(|existing| existing == &pattern) {
            exclude.push(pattern);
        }
    }
}

fn should_visit(entry: &walkdir::DirEntry, root: &Path) -> bool {
    if entry.path() == root {
        return true;
    }
    if !entry.file_type().is_dir() {
        return true;
    }
    !entry.file_name().to_str().is_some_and(|name| {
        matches!(
            name,
            ".git" | ".forge" | "Pods" | "build" | "DerivedData" | "xcuserdata"
        )
    })
}

fn path_to_wire(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn podfile_checksum(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes).lines().find_map(|line| {
        line.strip_prefix("PODFILE CHECKSUM:")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-pods-cache-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 基准形态：`Pods/Manifest.lock` 与 `Podfile.lock` 内容一致（真实 bin flavor 就是如此，
    /// 实测两者 sha256 都是 `b43f4fd1…`）⇒ key 与改动前逐字节相同，现有缓存不失效。
    /// 同时锁住"不为了算 key 去读 Pods 里的内容"（`huge-source` 不被读也能算出 key）。
    #[test]
    fn discover_keys_on_the_manifest_lock_inside_the_cached_pods_directory() {
        let root = temp_dir("discover");
        let project = root.join("acme_iOS");
        std::fs::create_dir_all(project.join("Pods")).unwrap();
        let lock = b"PODS:\n  - AFoo\nPODFILE CHECKSUM: abcdef0123456789\n";
        std::fs::write(project.join("Podfile.lock"), lock).unwrap();
        std::fs::write(project.join("Pods/Manifest.lock"), lock).unwrap();
        std::fs::write(project.join("Pods/huge-source"), b"not read for key").unwrap();

        let found = discover(&root)
            .unwrap()
            .input
            .expect("应该找到 Pods/Manifest.lock");
        let expected = Sha256::digest(lock)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(found.request.podfile_lock_sha256, expected);
        assert_eq!(found.request.podfile_checksum, "abcdef0123456789");
        assert_eq!(found.request.pods_path, "acme_iOS/Pods");
        assert!(found.request.is_well_formed());

        let _ = std::fs::remove_dir_all(root);
    }

    /// 🔴 本文件的核心回归：复刻「跑过一次 `just pods-arm-sim`」之后的真实形态。
    ///
    /// 那份状态里三样东西同时存在，且**字典序把 override lock 排在根 lock 前面**：
    /// ```text
    /// acme_iOS/.pure-arm-sim-overrides/pod-lock/Podfile.lock   内容与 Pods 配套(pure-arm)
    /// acme_iOS/Podfile.lock                                    已被脚本还原成 bin
    /// acme_iOS/Pods/Manifest.lock                              与 Pods 配套(pure-arm)
    /// ```
    /// 旧实现「路径排序取第一个」会选中 override 那份，于是 `pods_path` 指向
    /// `acme_iOS/.pure-arm-sim-overrides/pod-lock/Pods`——**一个不存在的目录**，
    /// 排除它是空操作，真正的 Pods 每次全量传，而缓存条目记的也是这个空路径。
    ///
    /// 断言两条，缺一不可：路径必须是真 Pods，key 必须来自 `Manifest.lock`（pure-arm 身份），
    /// 且**不等于**根 `Podfile.lock` 的 sha（bin 身份）——后者是判别力所在：
    /// 任何退回"用 `Podfile.lock` 当 key"的实现都会在这里红。
    #[test]
    fn discover_prefers_pods_manifest_lock_over_a_stray_flavor_lock_that_sorts_first() {
        let root = temp_dir("flavor-lock");
        let project = root.join("acme_iOS");
        let override_lock_dir = project.join(".pure-arm-sim-overrides/pod-lock");
        std::fs::create_dir_all(project.join("Pods")).unwrap();
        std::fs::create_dir_all(&override_lock_dir).unwrap();

        // pure-arm：与 Pods 配套的那份（脚本 :88 把 pod install 产出的 lock 挪到这里）
        let pure_arm = b"PODS:\n  - CCRoomSDK (2.8.2.3163.audio.arm)\nPODFILE CHECKSUM: pure-arm\n";
        // bin：脚本 :89 把 tracked lock 还原成的版本，与当前 Pods **不**配套
        let bin = b"PODS:\n  - CCRoomSDK (2.8.2.3163)\nPODFILE CHECKSUM: pure-arm\n";
        std::fs::write(project.join("Pods/Manifest.lock"), pure_arm).unwrap();
        std::fs::write(project.join("Podfile.lock"), bin).unwrap();
        std::fs::write(override_lock_dir.join("Podfile.lock"), pure_arm).unwrap();

        let found = discover(&root)
            .unwrap()
            .input
            .expect("应该找到真 Pods 目录");
        assert_eq!(
            found.request.pods_path, "acme_iOS/Pods",
            "必须指向真实存在的 Pods 目录；指向 .pure-arm-sim-overrides 下的路径就是那个静默缺陷"
        );
        let digest = |bytes: &[u8]| {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        assert_eq!(
            found.request.podfile_lock_sha256,
            digest(pure_arm),
            "key 必须来自与 Pods 配套的 Manifest.lock"
        );
        assert_ne!(
            found.request.podfile_lock_sha256,
            digest(bin),
            "key 不得来自已被脚本还原的根 Podfile.lock（那正是错配的来源）"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// 多份 `Pods/` 时选**最浅**的那份（工程自己的），而不是字典序第一。
    /// 深目录特意取名 `AAA`——**字典序在 `Pods` 之前**，所以"按路径字符串取第一个"的
    /// 实现会选错，只有真正按深度排序才选得对。
    #[test]
    fn discover_picks_the_shallowest_pods_directory_when_several_exist() {
        let root = temp_dir("shallowest");
        std::fs::create_dir_all(root.join("Pods")).unwrap();
        std::fs::create_dir_all(root.join("AAA/deep/Pods")).unwrap();
        std::fs::write(root.join("Pods/Manifest.lock"), b"PODFILE CHECKSUM: top\n").unwrap();
        std::fs::write(
            root.join("AAA/deep/Pods/Manifest.lock"),
            b"PODFILE CHECKSUM: deep\n",
        )
        .unwrap();

        let discovery = discover(&root).unwrap();
        let notice = discovery
            .notices
            .first()
            .expect("多份 Pods 目录必须产生一条用户可见信号")
            .clone();
        let found = discovery.input.expect("应该选中一份 Pods");
        assert_eq!(
            found.request.pods_path, "Pods",
            "工程根的 Pods 比 AAA/deep/Pods 浅，必须优先"
        );
        assert_eq!(found.request.podfile_checksum, "top");
        // 静默择一正是本次要消灭的那一类；信号既要有，也要说清"按什么规则选的"。
        assert!(
            matches!(notice, PodsCacheNotice::MultiplePodsDirectories { .. }),
            "实际：{notice:?}"
        );
        let rendered = notice.render_for_terminal();
        assert!(rendered.contains("多个 Pods 目录"), "{rendered}");
        assert!(
            rendered.contains("最浅优先"),
            "必须说明择一规则：{rendered}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// 某个候选没有 `PODFILE CHECKSUM` 时跳过它、继续试下一个，而不是放弃整个协商。
    #[test]
    fn discover_skips_a_manifest_lock_without_checksum_and_tries_the_next_candidate() {
        let root = temp_dir("skip-no-checksum");
        std::fs::create_dir_all(root.join("acme_iOS/Pods")).unwrap();
        std::fs::create_dir_all(root.join("other/Pods")).unwrap();
        std::fs::write(
            root.join("acme_iOS/Pods/Manifest.lock"),
            b"PODS:\n  - AFoo\n",
        )
        .unwrap();
        let usable = b"PODS:\n  - BFoo\nPODFILE CHECKSUM: usable\n";
        std::fs::write(root.join("other/Pods/Manifest.lock"), usable).unwrap();

        let found = discover(&root).unwrap().input.expect("应该退到下一个候选");
        assert_eq!(found.request.pods_path, "other/Pods");
        assert_eq!(found.request.podfile_checksum, "usable");

        let _ = std::fs::remove_dir_all(root);
    }

    /// 「本地没有 Pods、只靠 runner 缓存物化」这条路径必须保留：没有 `Pods/` 目录时允许用
    /// `Podfile.lock` 协商。此时 `pods_path` 在本地不存在是**正常形态**（没有实体可被错配），
    /// 不是异常——所以本测试断言它仍然产出请求，而不是断言它报错。
    #[test]
    fn discover_still_negotiates_from_podfile_lock_when_there_is_no_local_pods_directory() {
        let root = temp_dir("no-local-pods");
        let project = root.join("acme_iOS");
        std::fs::create_dir_all(&project).unwrap();
        let lock = b"PODS:\n  - AFoo\nPODFILE CHECKSUM: no-local-pods\n";
        std::fs::write(project.join("Podfile.lock"), lock).unwrap();
        assert!(
            !project.join("Pods").exists(),
            "前提：本地确实没有 Pods 目录"
        );

        let discovery = discover(&root).unwrap();
        let found = discovery.input.expect("本地无 Pods 时仍应协商缓存");
        assert_eq!(found.request.podfile_checksum, "no-local-pods");
        assert_eq!(
            found.request.pods_path, "acme_iOS/Pods",
            "路径就是命中后 runner 要物化的位置"
        );
        // 反向断言：只有一份 lock、且这是**受支持的正常形态**，不该打信号——
        // 误报会训练用户忽略信号，等于把信号废掉。
        assert!(
            discovery.notices.is_empty(),
            "单一 lock 的退化路径是正常形态，不该有信号：{:?}",
            discovery.notices
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// `Pods/` 在、`Manifest.lock` 不在 = 中断的 `pod install` 残骸
    /// （判据见 `docs/verification/18`）。此时**不**退化到 `Podfile.lock`：
    /// 那份 lock 无法被证明与这份 Pods 配套，宁可这次不协商缓存。
    #[test]
    fn discover_declines_negotiation_when_pods_exists_without_its_manifest_lock() {
        let root = temp_dir("interrupted-install");
        let project = root.join("acme_iOS");
        std::fs::create_dir_all(project.join("Pods")).unwrap();
        std::fs::write(
            project.join("Podfile.lock"),
            b"PODFILE CHECKSUM: whatever\n",
        )
        .unwrap();

        let discovery = discover(&root).unwrap();
        assert!(
            discovery.input.is_none(),
            "存在 Pods 目录但缺 Manifest.lock 时不该用 Podfile.lock 顶替——那可能命中另一个 flavor 的 Pods"
        );
        assert!(
            matches!(
                discovery.notices.as_slice(),
                [PodsCacheNotice::PodsRemnant { .. }]
            ),
            "拒绝协商必须留下信号（并且只有这一条）：{:?}",
            discovery.notices
        );
        // 信号里必须有**用户能做的动作**，否则用户只知道"这次没缓存"，不知道下一步。
        let rendered = discovery.notices[0].render_for_terminal();
        assert!(
            rendered.contains("pod install"),
            "必须给出可执行动作：{rendered}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// 🔴 reviewer 探针 P1 的复现：残骸守卫必须按【工程】生效，不能只挡"与这份 lock 同目录"的那一个。
    ///
    /// 形态：`acme_iOS/Pods` 是空残骸、根 lock 是 bin、override 目录里另有一份 arm lock。
    /// 按目录生效的写法会挡掉根 lock、**然后接受 override 那份** ⇒
    /// `pods_path = acme_iOS/.pure-arm-sim-overrides/pod-lock/Pods`——一个不存在的目录 ⇒
    /// 动态 exclude 是空操作、Pods 每次全量传，**与本次要修的缺陷同形**。
    #[test]
    fn discover_declines_negotiation_when_a_pods_remnant_exists_anywhere_in_the_project() {
        let root = temp_dir("remnant-elsewhere");
        let project = root.join("acme_iOS");
        let override_lock_dir = project.join(".pure-arm-sim-overrides/pod-lock");
        std::fs::create_dir_all(project.join("Pods")).unwrap(); // 空残骸：存在但无 Manifest.lock
        std::fs::create_dir_all(&override_lock_dir).unwrap();
        std::fs::write(project.join("Podfile.lock"), b"PODFILE CHECKSUM: bin\n").unwrap();
        std::fs::write(
            override_lock_dir.join("Podfile.lock"),
            b"PODFILE CHECKSUM: arm\n",
        )
        .unwrap();

        let discovery = discover(&root).unwrap();
        assert!(
            discovery.input.is_none(),
            "工程里存在任一 Pods 残骸时就不该再走 Podfile.lock 退化路径——否则会选中另一个目录的 lock，pods_path 又指向不存在的目录"
        );
        assert!(
            matches!(
                discovery.notices.as_slice(),
                [PodsCacheNotice::PodsRemnant { .. }]
            ),
            "实际：{:?}",
            discovery.notices
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// 退化路径（本地无 `Pods/`）上"选哪份 lock"**直接决定** `pods_path` 是不是一个存在的目录，
    /// 所以必须钉住：**字典序第一 ≠ 最浅那第一**。深目录特意取名 `AAA`——字典序在 `Podfile.lock`
    /// 之前，因此"按路径字符串取第一个"的实现会选到它。
    ///
    /// 变异验证：把 `by_shallowness(project_root, &podfile_locks)` 换回 `podfile_locks.iter()`
    /// （BTreeSet 的字典序），本测试两条断言都红。
    #[test]
    fn discover_fallback_picks_the_shallowest_podfile_lock_when_no_local_pods_exists() {
        let root = temp_dir("fallback-shallowest");
        let project = root.join("acme_iOS");
        let deep = project.join("AAA/pod-lock");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(project.join("Podfile.lock"), b"PODFILE CHECKSUM: shallow\n").unwrap();
        std::fs::write(deep.join("Podfile.lock"), b"PODFILE CHECKSUM: deep\n").unwrap();
        assert!(
            !project.join("Pods").exists(),
            "前提：本地没有 Pods 目录，走退化路径"
        );

        let discovery = discover(&root).unwrap();
        let notice = discovery
            .notices
            .first()
            .expect("多份 Podfile.lock 时必须说明选了哪份（否则 flavour 是静默决定的）")
            .clone();
        let found = discovery.input.expect("本地无 Pods 时仍应协商");
        assert_eq!(
            found.request.pods_path, "acme_iOS/Pods",
            "必须取靠工程根的那份 lock，pods_path 才是与它同目录拼出来的 acme_iOS/Pods"
        );
        assert_eq!(found.request.podfile_checksum, "shallow");
        assert!(
            matches!(notice, PodsCacheNotice::MultiplePodfileLocks { .. }),
            "实际：{notice:?}"
        );
        let rendered = notice.render_for_terminal();
        assert!(rendered.contains("多份 Podfile.lock"), "{rendered}");
        assert!(
            rendered.contains("最浅优先"),
            "必须说明按什么取的，以及想要别的 flavor 该怎么做：{rendered}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// 🔴 同一份 fixture 同时钉住 round 3 的 minor A 与 minor B。
    ///
    /// ① **信号必须说准"选中了哪一份"**。修复前信号在**选择之前**用"工程里全部
    ///    `Podfile.lock`"生成，于是它说"已按最浅优先取最靠工程根的那份"，实际选中的却是
    ///    `zz_other/Podfile.lock` —— 用户会照一个错误前提去查。
    /// ② **同目录守卫的承重**。`acme_iOS/Pods` 存在、但它的 `Manifest.lock` 缺
    ///    `PODFILE CHECKSUM` ⇒ 候选循环空手而归、残骸守卫也不触发（`Manifest.lock` 在），
    ///    只有 ② 能拦住"拿同目录的 `Podfile.lock` 去顶替一份 `Manifest.lock` 已损坏的 `Pods/`"。
    ///
    /// 变异验证（两条，都实测过）：
    ///   · 删掉同目录守卫 ⇒ `acme_iOS/Podfile.lock` **自己是好的**，`build_input` 会成功
    ///     ⇒ `pods_path` 变成 `acme_iOS/Pods`；
    ///   · 把 `selected` 填成 `fallback_locks[0]`（第一份）或 `.last()`（最后一份）⇒
    ///     命中下面的 sha256 不变量断言（选中项刻意排在中间，两种"按位置取"都填错）。
    #[test]
    fn discover_names_the_lock_it_actually_selected_when_the_shallowest_one_is_unusable() {
        let root = temp_dir("selected-not-shallowest");
        let project = root.join("acme_iOS");
        let selected_dir = root.join("m_selected");
        let trailing = root.join("zzz_trailing");
        std::fs::create_dir_all(project.join("Pods")).unwrap();
        std::fs::create_dir_all(&selected_dir).unwrap();
        std::fs::create_dir_all(&trailing).unwrap();
        // `acme_iOS/Pods` 有 Manifest.lock，但内容不可用（没有 CHECKSUM）
        std::fs::write(project.join("Pods/Manifest.lock"), b"PODS:\n").unwrap();
        // 这份**可用**，但它的同目录已有 `Pods/` ⇒ 必须被守卫跳过
        std::fs::write(project.join("Podfile.lock"), b"PODFILE CHECKSUM: bin\n").unwrap();
        // 🔴 真正该被选中的那份，刻意让它在字典序里**既不是第一份、也不是最后一份**：
        // 否则"取第一份/取最后一份"这类按位置取值的实现会蒙对（实测过：把 selected 填成
        // `fallback_locks.last()`，在原两份 lock 的 fixture 下 13 passed 全绿——因为被守卫
        // 跳过一份后，"最后一份"恰好就是真正选中的那份，它填对了，不是漏网）。
        std::fs::write(
            selected_dir.join("Podfile.lock"),
            b"PODFILE CHECKSUM: middle\n",
        )
        .unwrap();
        // 🔴 排最后一份：它的 `Podfile.lock` 同样**可用**，但刻意让它也被同目录守卫跳过——
        // 这样"按位置取最后一份"的实现依然会填错（保住 MUT-5），**同时** `eligible` 回到 1 份，
        // 于是"触发条件写成 `eligible > 1`"的坏实现会彻底静默、被本测试抓住（保住 MUT-4）。
        // ⚠️ 两个判别力必须在同一份 fixture 上共存：为了修一个而换 fixture、顺手丢掉另一个，
        // 正是本仓库记过的「修 A 的方式制造 B」。改这里之前先看下面那条 `skipped.len() == 2`。
        std::fs::create_dir_all(trailing.join("Pods")).unwrap();
        std::fs::write(trailing.join("Pods/Manifest.lock"), b"PODS:\n").unwrap();
        std::fs::write(
            trailing.join("Podfile.lock"),
            b"PODFILE CHECKSUM: trailing\n",
        )
        .unwrap();

        let discovery = discover(&root).unwrap();
        let found = discovery
            .input
            .expect("`acme_iOS/Pods` 不可用时应退到另一份可用的 lock");
        assert_eq!(
            found.request.pods_path, "m_selected/Pods",
            "同目录已有 Pods/（它的 Manifest.lock 坏了）时，不能用同目录的 Podfile.lock 顶替"
        );
        assert_eq!(found.request.podfile_checksum, "middle");

        let notice = discovery
            .notices
            .first()
            .expect("多份 Podfile.lock 时必须说明选了哪份")
            .clone();
        // 结构化断言优先：直接钉住"选中的是谁"这个字段，比文本匹配强。
        let (selected, skipped) = match &notice {
            PodsCacheNotice::MultiplePodfileLocks {
                selected, skipped, ..
            } => (selected.clone(), skipped.clone()),
            other => panic!("期望 MultiplePodfileLocks，实际：{other:?}"),
        };
        assert!(
            selected.contains("m_selected"),
            "信号必须写明【实际选中】的是 m_selected，而不是最靠工程根的那份：{selected}"
        );
        assert!(
            skipped.iter().any(|lock| lock.contains("acme_iOS")),
            "被同目录守卫跳过的那份要单独列出来，回答『为什么没用我以为的那份』：{skipped:?}"
        );
        assert_eq!(
            skipped.len(),
            2,
            "🔴 本 fixture 刻意让【两份】lock 都被同目录守卫跳过，使 eligible 只剩 1 份——只有\
             这样，「触发条件写成 eligible > 1」那种坏实现才会彻底静默、被本测试抓住。改动本\
             fixture 让某份 lock 重新 eligible 之前，先确认那两条判别力都还在：{skipped:?}"
        );
        // 🔴 不变量断言：`selected` 指向的那份 lock，其 sha256 必须**就是**本次协商实际用的 key。
        // 判据落在"内容对应关系"上，比"名字里含某个子串"强，也抗 fixture 改名。
        // ⚠️ 但它**拦不住"填了一个恰好等于正确项的值"**——那不是错误。所以让"按位置取"这种
        // 实现真正暴露的，是上面那份【选中项刻意排在中间、首尾两份都被守卫跳过】的 fixture，
        // 两条缺一不可。（只有这条断言、fixture 又是两份 lock 时，`fallback_locks.last()`
        // 恰好会填对，13 passed 全绿——实测过，所以 fixture 才改成现在这样。）
        let selected_bytes = std::fs::read(&selected).unwrap();
        let selected_sha: String = Sha256::digest(&selected_bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            selected_sha, found.request.podfile_lock_sha256,
            "`selected` 必须就是产生本次 key 的那份 lock；填任何别的一份都算『说错选中谁』"
        );

        let rendered = notice.render_for_terminal();
        assert!(
            rendered.contains(&format!(
                "已在【可用的候选】中按「最浅优先」选中：{selected}"
            )),
            "「选中」后面必须紧跟【实际选中】的路径，且限定词要在前面（否则读起来自相矛盾）：{rendered}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// 🔴 round 3 minor C（`[R3-silent]`）：**协商被放弃、终端一个字都没有**的最后一种形态。
    /// `build_input` 里每个 `return None` 都只写了 tracing，不设 `RUST_LOG` 时终端一无所知
    /// ——"静默降级"正是本次要消灭的那一类。
    ///
    /// 同一条测试里钉住**反向判据**（防"修静默"修成"到处响"）：既无 `Pods/` 也无
    /// `Podfile.lock` 的工程（如 Android）必须**保持静默**。
    #[test]
    fn discover_reports_when_pods_input_is_unusable_instead_of_silently_giving_up() {
        let root = temp_dir("unusable-input");
        let project = root.join("acme_iOS");
        std::fs::create_dir_all(project.join("Pods")).unwrap();
        std::fs::write(project.join("Pods/Manifest.lock"), b"PODS:\n").unwrap(); // 缺 CHECKSUM
        std::fs::write(project.join("Podfile.lock"), b"PODFILE CHECKSUM: bin\n").unwrap();

        let discovery = discover(&root).unwrap();
        assert!(
            discovery.input.is_none(),
            "`Manifest.lock` 缺 CHECKSUM、同目录的 lock 又被守卫挡住 ⇒ 没有任何可用输入"
        );
        assert!(
            matches!(
                discovery.notices.as_slice(),
                [PodsCacheNotice::NoUsablePodsInput { .. }]
            ),
            "放弃协商必须留下信号，且只有这一条：{:?}",
            discovery.notices
        );
        let rendered = discovery.notices[0].render_for_terminal();
        assert!(
            rendered.contains("pod install"),
            "给出可执行动作：{rendered}"
        );

        // 反向：非 iOS 工程（既无 Pods 也无 Podfile.lock）必须静默。
        let android = temp_dir("unusable-input-android");
        std::fs::create_dir_all(android.join("app/src")).unwrap();
        let quiet = discover(&android).unwrap();
        assert!(quiet.input.is_none());
        assert!(
            quiet.notices.is_empty(),
            "非 iOS 工程对 Pods 缓存一无所求，提醒只会变成噪音：{:?}",
            quiet.notices
        );

        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(android);
    }

    /// `Pods` 是**指向真实 Pods 目录的符号链接**时也要能找到。
    /// 这条同时钉住"删掉那条按父目录名匹配 `Manifest.lock` 的分支没有改变行为"——
    /// 真正收住符号链接形态的是目录分支里 `is_file()` 会跟随链接（walkdir 不跟随链接下降，
    /// 所以 `Pods/Manifest.lock` 这条 entry 永远不会被 yield）。
    #[cfg(unix)]
    #[test]
    fn discover_finds_pods_through_a_directory_symlink() {
        let root = temp_dir("pods-symlink");
        let project = root.join("acme_iOS");
        let real_store = root.join("real-pods-store");
        std::fs::create_dir_all(&real_store).unwrap();
        std::fs::write(
            real_store.join("Manifest.lock"),
            b"PODFILE CHECKSUM: via-symlink\n",
        )
        .unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::os::unix::fs::symlink(&real_store, project.join("Pods")).unwrap();

        let found = discover(&root)
            .unwrap()
            .input
            .expect("Pods 是符号链接时也应该找到");
        assert_eq!(found.request.pods_path, "acme_iOS/Pods");
        assert_eq!(found.request.podfile_checksum, "via-symlink");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn discover_uses_pods_manifest_lock_even_without_any_podfile_lock() {
        let root = temp_dir("manifest-only");
        let project = root.join("acme_iOS");
        std::fs::create_dir_all(project.join("Pods")).unwrap();
        let manifest = b"PODS:\n  - AFoo\nPODFILE CHECKSUM: manifest-only\n";
        std::fs::write(project.join("Pods/Manifest.lock"), manifest).unwrap();

        let found = discover(&root)
            .unwrap()
            .input
            .expect("只有 Manifest.lock 时也应该协商");
        let expected = Sha256::digest(manifest)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(found.request.podfile_lock_sha256, expected);
        assert_eq!(found.request.podfile_checksum, "manifest-only");
        assert_eq!(found.request.pods_path, "acme_iOS/Pods");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn dynamic_exclude_adds_the_directory_and_all_descendants_idempotently() {
        let mut exclude = vec![".git".to_string()];
        append_dynamic_exclude(&mut exclude, "acme_iOS/Pods");
        append_dynamic_exclude(&mut exclude, "acme_iOS/Pods");
        assert!(exclude.iter().any(|item| item == "acme_iOS/Pods"));
        assert!(exclude.iter().any(|item| item == "acme_iOS/Pods/**"));
        assert_eq!(
            exclude
                .iter()
                .filter(|item| item.as_str() == "acme_iOS/Pods")
                .count(),
            1
        );
        assert_eq!(
            exclude
                .iter()
                .filter(|item| item.as_str() == "acme_iOS/Pods/**")
                .count(),
            1
        );
    }
}
