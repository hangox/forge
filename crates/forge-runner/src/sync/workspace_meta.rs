//! `workspace.json`——**这个文件名与结构是这批的设计留白，由这次实现补上**（不是抄文档）。
//!
//! docs/runner/01 只给了 `manifest.json`（内容仅 `{version, entries}`）的形态；但
//! `PUT workspace-init` 要求"同步规则必须随同步通道到达，并持久化在 workspace 上"
//! （docs/runner/02），`docs/runner/02` 的 reservation 一节也要求"写入 workspace 元数据的
//! reservation 段并持久化"——两处都点名了"workspace 元数据"，但**三篇设计文档
//! （`runner/01`/`02`/`04`）都没有说这是哪个文件、哪个字段**（team-lead 已经把这个缺口
//! 转达给我，要求定下来后回填文档）。
//!
//! 决定：**不塞进 `manifest.json`**（那个文件的形态在 docs/runner/01 已经钉死为
//! `{version, entries}`，混进规则哈希/reservation 会让"manifest 是账本"这个单一职责变得
//! 模糊，也会让 `Manifest::store()` 的调用点被迫在"只是想改规则"的场景下也重写一遍
//! entries）；**单开一个 `workspace.json`**，跟 `manifest.json` 同目录、同一套原子写
//! （临时文件 + rename）。
//!
//! reservation 持久化到这个文件、走跟 manifest 完全相同的落盘机制，是这批要满足的硬约束
//! （team-lead 原话）：**不能用内存 HashMap**——那样 runner 重启后所有 reservation 会
//! 凭空消失，而 docs/runner/02「续期：随心跳对账」那整段论证的前提就是"reservation 会被
//! 持久化、能被心跳刷新 expiresAt"，放内存里这个前提直接不成立，且不会有任何测试报警，
//! 直到某次 runner 重启后 reservation 凭空消失才会暴露。
//!
//! 【范围演进】这个文件最初（workspace-init/manifest-version/manifest/changeset 那批）
//! 只做了"定义 + 落盘/读盘机制 + changeset 读它做校验"，没有任何路径写入 `Some(Reservation)`
//! ——刻意把"存储机制"和"写入它的业务逻辑"分两批做，机制先做对，不用等 `reserve` 一起来
//! 再回头改存储形态。**这批（`reserve` 端点）把写入路径接上了**（`api/sync.rs::reserve`），
//! 见该 handler 顶部注释。心跳驱动的续期/清除随后也已接入：`main.rs::heartbeat_loop`
//! 读取 `activeReservations` 并调用 `WorkspaceStore::reconcile_reservations`（当前实现见
//! `crates/forge-runner/src/main.rs:774-779`）。本文件里的 `is_expired` 仍是单次 reserve
//! 检查使用的兜底判据，不要再把心跳对账写成尚未接入。

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::fs;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WorkspaceMeta {
    /// `PUT workspace-init` 写入的同步规则 hash——`None` 表示这个 workspace 还没被
    /// `workspace-init` 初始化过（对应 `404 NO_WORKSPACE`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_rules_hash: Option<String>,
    /// `workspace-init` 请求体里的 `syncRules.exclude` 原始模式列表——只存 hash 不够：
    /// manifest 重建（`workspace-init` 自己）和 changeset 的防御性校验（docs/runner/04
    /// 「exclude 规则在 runner 侧的角色」②：upserts/deletes 里出现 exclude 内路径直接
    /// 422）都需要真正的模式列表，不只是它的指纹。runner 不解析 `.forge/config.toml`，
    /// 规则的唯一来源就是这个请求体，所以必须原样存下来，不能只存 hash 然后指望别处能
    /// 反推回模式——`entries`（manifest）是过滤后的结果，规则本身不在其中，推不回去。
    #[serde(default)]
    pub exclude: Vec<String>,
    /// 见文件头——这批只落盘/读盘，没有任何写入 `Some` 的路径（`reserve` 是下一批）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservation: Option<Reservation>,
    /// 【#92】git-base 对齐到的 commit——`None` 表示这个 workspace 还没走过 git-base 同步
    ///（changeset/full 路径不设置它，只有 git-base 对齐时写）。`workspaces/report` 上报给
    /// manager 作 `workspaces.syncedCommit`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced_commit: Option<String>,
    /// 【#92】这个 workspace 上一次构建结束的时间戳（unix epoch 毫秒）——`None` 表示还没
    /// 构建过。构建收尾时写一次，`workspaces/report` 上报给 manager 作 LRU 回收候选的
    /// `lastBuildAt`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_build_at_ms: Option<i64>,
    /// 最近一次 workspace-init 声明的 Podfile.lock 内容 key；即使 miss 也保留，供成功构建
    /// 后把当前 Pods 回填到同一个 cache entry。没有 Pods 输入时清空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pods_cache_key: Option<String>,
    /// 最近一次协商时从 lock 文件读取的 `PODFILE CHECKSUM:`，用于回填和命中后的二次校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pods_cache_manifest_checksum: Option<String>,
    /// Pods 目录相对于 workspace `src/` 的路径，例如 `acme_iOS/Pods`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pods_cache_path: Option<String>,
    /// 最近一次 workspace-init 是否真的从 published cache 物化了 Pods；只有 false 才允许
    /// 成功构建回填，避免用命中的共享内容覆盖缓存。
    #[serde(default)]
    pub pods_cache_hit: bool,
    /// #52：**自上一次 `reserve` 冻结以来，这个 workspace 累计经历过的同步步骤**——是一个
    /// 有序的 `Vec`，不是"当前状态"的单个快照。`changeset`/`full`/`git_base` 三个 handler
    /// 完成时都是**追加**（`push`）一步，不是覆盖；`reserve`（这批唯一知道 job_id 的同步
    /// 端点）把整个 `Vec` 原样"冻结"进一份 per-job 快照（`exec/sync_snapshot.rs`），然后
    /// **清空**这个字段，供下一次构建重新累积。
    ///
    /// 【reviewer 实测揪出的真实 bug，这是设计上的修复，不只是改个判断条件】第一版这里是
    /// `Option<SyncSummary>`（覆盖语义）——真实场景里"git-bundle → git-base 对齐 →
    /// 紧接着一次 changeset 推未提交差异"是文档描述的正常组合流程（docs/client/03），
    /// 覆盖语义下第二步的 changeset 会把第一步 git-base 带来的全部文件变化整个吃掉，
    /// `reserve` 冻结时用户只会看到"这次构建只同步了一个未提交文件"，git-base 对齐带来的
    /// 一批 commit 改动凭空消失——**这比"显示上一次的旧列表"更隐蔽**：旧列表至少是一份
    /// 真实存在过的记录，只是过期了；这个是同一次构建的前半段被自己的后半段吃掉，用户看到
    /// 的是残缺的真相，且没有任何迹象表明它残缺。
    ///
    /// 【为什么不把多步合并成一个扁平列表，而是保留成分步的 `Vec`（team-lead 拍板）】
    /// git-base 的"变更"（相对上一个 git commit）和 changeset 的"变更"（相对上一次同步的
    /// 工作区状态）**参照系完全不同**：同一个文件在 git-base 里被 modified、在 changeset
    /// 里又被 deleted，合并后语义无法定义。这跟"full 模式不列清单只报总数"是同一类
    /// 判断——不同参照系的"变更"不该混进同一个列表里冒充"同一件事"，展示层必须按步骤分段
    /// 呈现，各自保留自己的语义。
    ///
    /// 【`unchanged_since_last_build` 判据因此变得更简单，不再需要单独的版本号字段】
    /// 曾经用一个额外的 `last_reserved_sync_version` 字段记录上一次冻结时的版本号、跟
    /// 当前版本比较——这个字段被 workspace-init 的规则重建污染过一次（重建会推进
    /// `manifest.version` 但不产出真正的同步步骤，见 commit 历史）。现在直接判
    /// **这个 `Vec` 是否为空**：`reserve` 冻结前它是空的，就说明上一次冻结（或
    /// workspace 刚初始化，从未冻结过）之后没有发生任何一次 changeset/full/git-base——
    /// workspace-init 的规则重建从不写这个字段，天然不会污染这个判据，不需要再额外排除。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_sync_steps: Vec<SyncSummary>,
    /// #64，reviewer 复核 #52 时实测确认的真实缺口：`pending_sync_steps` 曾经完全没有步数
    /// 上限——daemon 的"预同步"是常态后台行为（`docs/client/03`「预同步的触发策略」：
    /// 200ms 去抖静默期一到就推，不等真正提交构建），一个开发者写几个小时代码、期间没有
    /// 触发一次 `reserve`，每次保存都会让 `pending_sync_steps` 再长一个元素——reviewer
    /// 连续推了 50 次 changeset 不 reserve，实测 `pending_sync_steps.len() == 50` 印证过
    /// 这条路径是真的会被走到，不是假设场景。`push_sync_step`（下面）是唯一的写入口，
    /// 超过 `MAX_PENDING_SYNC_STEPS` 时会丢弃最老的几步并把这个字段设成 `true`——跟
    /// `SyncSummary::truncated` 是同一类"不能悄悄丢信息"的处理，前端必须显式提示"还有
    /// 更早的步骤未显示"，不能让人以为这就是完整的同步历史。`reserve` 冻结时把这个字段
    /// 连同 `pending_sync_steps` 一起 `mem::take`，为下一次构建重新累积做准备。
    #[serde(default)]
    pub pending_sync_steps_truncated: bool,
}

/// 一次同步的方式——三种机制语义不同，不能把输出混成一个看起来一样的列表（team-lead
/// 原话）：`changeset` 是真正的增量 diff（有意义的增/改/删列表）；`full` 是整树覆盖，
/// 没有"改了哪些文件"这个概念，只有"这次是全量，共 N 个文件"；`git_base` 是 git worktree
/// checkout，"改了什么"由 `git diff --name-status` 定义，来源和 `changeset` 完全不同的
/// 两套路径不能共用同一份列表语义。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    Changeset,
    Full,
    GitBase,
}

/// 5000 条上限（team-lead 认可的数字）：acme-app 是万级文件工程，一次全量/大规模 changeset
/// 无脑列全量路径会把这份 JSON 撑到不合理的大小（且对用户没有实际可读性）。截断后
/// `truncated=true`，前端必须显式提示"还有更多，这里只显示前 N 条"（team-lead 明确要求，
/// 不能让人以为总共就这么多）——每个列表（added/modified/deletes）独立计数、独立截断，
/// 不是三者共用一个预算。
pub const MAX_SYNC_SUMMARY_ENTRIES: usize = 5000;

/// #64：`pending_sync_steps`（累加到下次 `reserve` 才清空）的步数上限。
///
/// 数字怎么来的——`docs/client/03-同步实现.md`「预同步的触发策略（定案）」实测参数：
/// 去抖静默期 200ms 一到就推一次（不等真正构建），失败退避最长 15s 后置 dirty 等下一批，
/// 首选 runner 轮询在 daemon 有事件时是 60s、空闲 5min 后降到 5min。也就是"两次真正构建之间
/// daemon 空跑多久、推了多少次"这件事完全不由这里控制——一个开发者写几个小时代码不触发构建
/// （比如只是在改一个跟当前任务无关的模块、没打算马上编译），期间每次保存都可能各自独立触发
/// 一次 200ms 去抖后的 changeset 推送，量级可以轻松到几十上百步（reviewer 复核 #52 时用 50
/// 次连续 changeset 验证过这条路径确实会被走到，不是纸面推演）。
///
/// 200 这个值不是从上面的参数精确反推出来的公式解——没有一个"多久算太久"的硬性协议要求，
/// 这里标一下置信度：这是权衡出来的经验值，不是严格推导。取舍是：调得比 reviewer 实测的 50
/// 更宽松，避免一次几小时的正常开发 session（几十次保存很正常）就频繁触发截断、丢正常场景
/// 下用户本来想看的历史；但仍然是个远小于"无限增长"的硬上限，防住 §上面文档描述的真实病理
/// 场景（daemon 长期挂着几天不触发构建）。200 步 × 每步最多 `MAX_SYNC_SUMMARY_ENTRIES`×3
/// 条路径，最坏情况下单个 workspace.json 仍然有上界，不会随会话时长无限膨胀。
///
/// 超限后的处理是"丢最老的、留最新的"，不是"强制触发一次 reserve 冻结"——**后者在架构上
/// 做不到**：`reserve` 是唯一同时拿到 `job_id`/`job_secret` 的端点（见 `api/sync.rs::reserve`
/// 顶部注释），changeset/full/git-base 三个写入点根本不知道这次构建的 job 是谁、也就没有
/// 冻结快照要写向哪个 `{job_id}.sync-files.json` 的答案——在这三处强行"伪造"一次冻结没有
/// 合法的目标文件。相比之下"留最新、丢最老"总能在原地做，且用户更关心的通常是"最近发生了
/// 什么"而不是很久以前的第一步，语义上也说得通。
pub const MAX_PENDING_SYNC_STEPS: usize = 200;

/// `workspace.json.pending_sync_steps` 里的一个元素——**一次** changeset/full/git-base
/// 调用产出的摘要，不是 workspace 的"当前状态"（见上面 `WorkspaceMeta::pending_sync_steps`
/// 的文档：同一次构建可能累积多个这样的步骤）。`full` 模式下 `added`/`modified`/`deletes`
/// 恒为空、`truncated` 恒为 `false`——不是"忘了填"，是这三个字段对全量同步没有意义（协议上
/// 用"空列表"表达"这个模式不产出列表"，读者不应该把"全量模式下列表为空"解读成"这次全量
/// 同步没有任何文件"，展示层必须按 `mode` 分支渲染，不能对着 `added.is_empty()` 之类的
/// 字段做判断）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncSummary {
    pub mode: SyncMode,
    /// 这一步完成后的 manifest 版本——纯展示用的元信息（前端每一步旁边标一下版本号），
    /// 不再承担判断"是否发生过新同步"的职责，那个判据现在是
    /// `WorkspaceMeta::pending_sync_steps.is_empty()`。
    pub manifest_version: u64,
    /// 这次同步涉及的文件总数——`changeset`/`git_base` 等于 added/modified/deletes 三个
    /// 列表长度之和**在截断之前的真实值**（不是截断后 Vec 的长度），`full` 等于 tar 里的
    /// 条目总数。前端展示"共 N 个文件"时读这个字段，不要自己数列表长度（截断后数出来的是
    /// 错的）。
    pub total_files: u64,
    /// 新增（changeset：这次上传前 manifest 里没有这个路径；git_base：`git diff
    /// --name-status` 报 `A`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    /// 修改（changeset：上传前 manifest 已有这个路径；git_base：`git diff --name-status`
    /// 报 `M`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modified: Vec<String>,
    /// 删除。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deletes: Vec<String>,
    /// `added`/`modified`/`deletes` 里任意一个被截断到 `MAX_SYNC_SUMMARY_ENTRIES` 就是
    /// `true`——前端据此渲染"还有更多"提示。
    #[serde(default)]
    pub truncated: bool,
}

impl SyncSummary {
    /// 把可能超长的路径列表截到 `MAX_SYNC_SUMMARY_ENTRIES`，返回是否发生了截断——
    /// `added`/`modified`/`deletes` 三处调用点共用这一份逻辑，不各写一遍截断判断。
    pub fn truncate_list(list: &mut Vec<String>) -> bool {
        if list.len() > MAX_SYNC_SUMMARY_ENTRIES {
            list.truncate(MAX_SYNC_SUMMARY_ENTRIES);
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Reservation {
    pub reservation_id: String,
    pub job_id: String,
    pub manifest_version: u64,
    pub expires_at_ms: i64,
}

impl Reservation {
    /// docs/design/03:354「reservation 携带 `expiresAt`，超时自动失效」——两层清除机制里的
    /// 兜底层。主路径是 `heartbeat_loop` 读取 `activeReservations` 后调用
    /// `WorkspaceStore::reconcile_reservations`（`crates/forge-runner/src/main.rs:774-779`）。
    /// **这不是权宜之计，是文档明确要求的第二层防线**：只要主路径暂时没覆盖到或恰好错过一轮，
    /// 这条本地过期检查仍是防止 workspace 被永久卡死的东西——reviewer
    /// 核实过：一个 workspace 一旦被成功预留过一次，若这里不检查过期，之后任何一次 `reserve`
    /// 都会撞上 `ALREADY_RESERVED`，没有任何自愈路径，因为 crate 里没有别处会清掉
    /// `reservation` 字段。
    ///
    /// `now_ms` 由调用方传入而不是内部调用 `SystemTime::now()`——纯函数，方便测试构造
    /// "过去"的时间点，不需要真的等待或依赖系统时钟。
    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_at_ms <= now_ms
    }
}

const WORKSPACE_META_FILE: &str = "workspace.json";
const WORKSPACE_META_TMP_FILE: &str = "workspace.json.tmp";

impl WorkspaceMeta {
    pub async fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(WORKSPACE_META_FILE);
        match fs::read(&path).await {
            Ok(raw) => serde_json::from_slice(&raw).with_context(|| format!("解析 workspace.json 失败: {}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("读取 workspace.json 失败: {}", path.display())),
        }
    }

    /// 原子写，跟 `Manifest::store()` 同一套机制（临时文件 + fsync + rename）——两个文件
    /// 独立更新，不是同一次写入，所以没有"两个文件要不要合成一次原子操作"的问题：
    /// workspace-init 只碰这个文件，changeset/full 只碰 manifest.json，各自的原子性
    /// 各自满足即可，没有需要跨文件保证的复合不变量。
    ///
    /// `owner`：写完 chown 成目标属主——跟 `Manifest::store` 同一个理由（2026-08-28 现场
    /// 证据：root runner 重写过 workspace.json 的 workspace，元数据属主全翻成了 root），
    /// 且同样收在这个唯一写入口里，不散在各调用点。
    pub async fn store(&self, dir: &Path, owner: &crate::ownership::WorkspaceOwner) -> Result<()> {
        let tmp = dir.join(WORKSPACE_META_TMP_FILE);
        let raw = serde_json::to_vec(self).context("序列化 workspace.json 失败")?;
        let mut file = fs::File::create(&tmp).await.with_context(|| format!("创建 {} 失败", tmp.display()))?;
        use tokio::io::AsyncWriteExt;
        file.write_all(&raw).await.with_context(|| format!("写入 {} 失败", tmp.display()))?;
        file.sync_all().await.with_context(|| format!("fsync {} 失败", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, dir.join(WORKSPACE_META_FILE)).await.with_context(|| format!("rename {} 失败", tmp.display()))?;
        owner
            .chown_path(&dir.join(WORKSPACE_META_FILE))
            .with_context(|| format!("chown {} 失败（workspace 属主配置与 runner 进程身份不匹配？）", dir.join(WORKSPACE_META_FILE).display()))?;
        Ok(())
    }

    /// #64：把一个新的同步步骤追加进 `pending_sync_steps`，并统一在这里强制
    /// `MAX_PENDING_SYNC_STEPS` 上限——changeset/full/git-base 三个写入点（`api/sync.rs`
    /// 的两个 handler、`api/git.rs` 的 git_base handler）**都必须走这个方法，不能再各自直接
    /// `.pending_sync_steps.push(...)`**，否则上限只会在写对了的那个调用点生效，等于没有
    /// 上限。超限时丢最老的（`remove(0)`），保留最新的 `MAX_PENDING_SYNC_STEPS` 步，并把
    /// `pending_sync_steps_truncated` 置 `true`——这个标记只由这里置位，只由 `reserve` 的
    /// `mem::take` 清零，中间任何一次 push 都不会把它清回 `false`（一旦这次构建期间发生过
    /// 截断，这个事实要一直保留到冻结那一刻，不能被后续某次没有触发截断的 push 悄悄抹掉）。
    pub fn push_sync_step(&mut self, step: SyncSummary) {
        self.pending_sync_steps.push(step);
        if self.pending_sync_steps.len() > MAX_PENDING_SYNC_STEPS {
            let overflow = self.pending_sync_steps.len() - MAX_PENDING_SYNC_STEPS;
            self.pending_sync_steps.drain(0..overflow);
            self.pending_sync_steps_truncated = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_expired_compares_against_the_passed_in_clock_not_a_real_one() {
        let r = Reservation { reservation_id: "rsv_x".to_string(), job_id: "job_x".to_string(), manifest_version: 1, expires_at_ms: 1_000 };
        assert!(!r.is_expired(999), "还没到期");
        assert!(r.is_expired(1_000), "恰好到期（边界算过期，不算仍然有效）");
        assert!(r.is_expired(1_001), "已经过期");
    }

    #[tokio::test]
    async fn store_then_load_round_trips_reservation() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-wsmeta-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let meta = WorkspaceMeta {
            sync_rules_hash: Some("sha256:abc".to_string()),
            exclude: vec![".git/".to_string(), "**/build/".to_string()],
            reservation: Some(Reservation {
                reservation_id: "rsv_test0000000000".to_string(),
                job_id: "job_test0000000000".to_string(),
                manifest_version: 44,
                expires_at_ms: 1_786_958_700_000,
            }),
            pending_sync_steps: vec![
                SyncSummary {
                    mode: SyncMode::GitBase,
                    manifest_version: 43,
                    total_files: 5,
                    added: vec!["c.txt".to_string()],
                    modified: vec![],
                    deletes: vec![],
                    truncated: false,
                },
                SyncSummary {
                    mode: SyncMode::Changeset,
                    manifest_version: 44,
                    total_files: 2,
                    added: vec!["a.txt".to_string()],
                    modified: vec!["b.txt".to_string()],
                    deletes: vec![],
                    truncated: false,
                },
            ],
            pending_sync_steps_truncated: false,
            ..Default::default()
        };
        meta.store(&dir, &crate::ownership::WorkspaceOwner::default()).await.expect("store 失败");

        let loaded = WorkspaceMeta::load(&dir).await.expect("load 失败");
        assert_eq!(loaded, meta);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_list_reports_truncation_only_when_it_actually_cuts_something() {
        let mut short = vec!["a".to_string(), "b".to_string()];
        assert!(!SyncSummary::truncate_list(&mut short), "没超上限不应该报 truncated");
        assert_eq!(short.len(), 2);

        let mut long: Vec<String> = (0..MAX_SYNC_SUMMARY_ENTRIES + 10).map(|i| i.to_string()).collect();
        assert!(SyncSummary::truncate_list(&mut long), "超过上限应该报 truncated");
        assert_eq!(long.len(), MAX_SYNC_SUMMARY_ENTRIES, "截断后长度应该恰好等于上限");

        let mut exact: Vec<String> = (0..MAX_SYNC_SUMMARY_ENTRIES).map(|i| i.to_string()).collect();
        assert!(!SyncSummary::truncate_list(&mut exact), "恰好等于上限不算截断（边界不算超）");
    }

    fn dummy_step(manifest_version: u64) -> SyncSummary {
        SyncSummary { mode: SyncMode::Changeset, manifest_version, total_files: 1, added: vec![format!("f{manifest_version}.txt")], modified: vec![], deletes: vec![], truncated: false }
    }

    #[test]
    fn push_sync_step_does_not_truncate_while_under_the_cap() {
        let mut meta = WorkspaceMeta::default();
        for i in 0..MAX_PENDING_SYNC_STEPS {
            meta.push_sync_step(dummy_step(i as u64));
        }
        assert_eq!(meta.pending_sync_steps.len(), MAX_PENDING_SYNC_STEPS, "恰好等于上限不应该丢任何一步");
        assert!(!meta.pending_sync_steps_truncated, "没超限不该被标记为截断过");
        assert_eq!(meta.pending_sync_steps[0].manifest_version, 0, "没超限时最早的一步应该还在");
    }

    #[test]
    fn push_sync_step_drops_oldest_and_sets_truncated_flag_once_over_the_cap() {
        let mut meta = WorkspaceMeta::default();
        // 推 MAX + 3 步，超限 3 次。
        for i in 0..MAX_PENDING_SYNC_STEPS + 3 {
            meta.push_sync_step(dummy_step(i as u64));
        }
        assert_eq!(meta.pending_sync_steps.len(), MAX_PENDING_SYNC_STEPS, "超限后长度应该被钳制在上限，不是无限增长");
        assert!(meta.pending_sync_steps_truncated, "超过上限必须置位截断标记");
        // 丢的是最老的 3 步（manifest_version 0/1/2），留下来的应该是最新的一段，
        // 第一个元素是第 4 次 push（manifest_version == 3）。
        assert_eq!(meta.pending_sync_steps[0].manifest_version, 3, "应该丢最老的，留最新的");
        assert_eq!(meta.pending_sync_steps.last().unwrap().manifest_version, (MAX_PENDING_SYNC_STEPS + 2) as u64, "最新一步必须还在");
    }

    #[test]
    fn push_sync_step_truncated_flag_stays_true_even_after_a_later_push_that_alone_would_not_overflow() {
        let mut meta = WorkspaceMeta::default();
        for i in 0..MAX_PENDING_SYNC_STEPS + 1 {
            meta.push_sync_step(dummy_step(i as u64));
        }
        assert!(meta.pending_sync_steps_truncated, "第一次越界应该已经置位");

        // 再 push 一步——这一步单独看并不会造成新的越界判断（push 后长度还是钳制在上限），
        // 但历史上这次构建期间确实发生过截断，这个事实不能被后续没有再次触发截断的 push 抹掉。
        meta.push_sync_step(dummy_step(9999));
        assert!(meta.pending_sync_steps_truncated, "标记只应该被 reserve 的 mem::take 清零，普通 push 不应该把它清回 false");
    }

    #[tokio::test]
    async fn load_missing_file_returns_uninitialized_meta() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-wsmeta-missing-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let loaded = WorkspaceMeta::load(&dir).await.expect("不存在的 workspace.json 应该返回默认值而不是 Err");
        assert!(loaded.sync_rules_hash.is_none(), "未初始化的 workspace 不应该有 sync_rules_hash");
        assert!(loaded.reservation.is_none());
        assert!(loaded.pending_sync_steps.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
