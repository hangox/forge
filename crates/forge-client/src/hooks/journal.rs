//! client.after 本地执行的持久化记录（docs/design/28 §五.2）。
//!
//! 记的是"这次本地执行到哪一步了"，不是远端 job 状态（那个 manager 自己管，本地不重复
//! 维护一份）。存在的目的：client 崩溃/被杀之后，下次调用能诚实回答"上次跑到哪了"，
//! 不假装从头开始重跑——client.after 常见用途是签名/上传/装机这类有外部副作用的动作，
//! 悄悄重放可能重复分发一个已经发出去的产物。
//!
//! **这个模块只管"记录本身"**（原子读写 + 查询 + 加锁），不管"看到 Running 但没人在跑
//! 时该怎么办"（那是识别"进程崩溃留下的陈旧 Running"、决定要不要 `--resume-hooks`/
//! `--rerun-hooks` 的恢复逻辑，属于实际接线那一批——见 `hooks` 模块文档）。

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::project::{HookOn, HookPhase, HookSpec};
use crate::hooks::context::StepResult;

/// 28 号 §五.2 原话："pending→running→succeeded/failed/unknown/canceled"。`Unknown`
/// 是这五个之一——它可以被显式写入（比如恢复逻辑判定"上次留下的 Running 已经不可信，
/// 落盘成 Unknown"），这个类型本身不阻止任何转换顺序，转换纪律由调用方（恢复逻辑）负责。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown,
    Canceled,
}

impl JournalStatus {
    /// 终态——恢复逻辑据此判断"这个 attempt 还用不用管"。`Running`/`Pending` 不是终态：
    /// 前者可能是真的还在跑（本进程自己刚起的），也可能是陈旧的（恢复逻辑要去甄别）。
    ///
    /// 🔴 **这条判据不等于"删除这个 attempt 的本地目录是安全的"**——`Unknown` 从恢复
    /// 逻辑的角度是终态（不用再去尝试确认了），但从"这个 attempt 对应的孤儿子进程是否
    /// 真的已经结束、有没有产生过外部副作用"这个角度，`Unknown` 恰恰意味着"我们试过
    /// 确认但确认不了"——这跟"已经确认安全"是完全相反的两件事。凡是要回答"这份记录
    /// 描述的执行，安全性有没有被确认过"，用 [`Self::is_unconfirmed`]，不要用这个方法
    /// （2026-09-09 transport-detective 复核发现的真实缺陷：GC 曾经直接用
    /// `!is_terminal()` 判断"是否需要保护"，导致 `Unknown` 状态的 attempt 被当成"安全"
    /// 处理——`Unknown` 恰恰是最不确定的那一种）。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Unknown | Self::Canceled)
    }

    /// 是否处于"还不能确定安全"的状态——`client.after` 的钩子子进程可能还在真的跑
    /// （`Pending`/`Running`），也可能是曾经尝试确认但确认不了（`Unknown`：恢复逻辑
    /// 判定"上次留下的 Running 已经不可信"之后落盘的状态，见类型文档）——三者的共同点
    /// 是"没有人能拍胸脯说这次执行已经安全结束、不会再有后续副作用"，只有
    /// `Succeeded`/`Failed`/`Canceled` 三个真正的终态才算确认过。
    ///
    /// **任何要判断"删除这份记录对应的本地文件是否安全"的调用方，必须用这个方法，
    /// 不要用 [`Self::is_terminal`]**——本仓库记过"两套 retryable 定义并存"同族事故，
    /// 判据是"假设做这件事的人完全不知道这条纪律，他还会不会犯这个错？"——两个方法
    /// 名字长得像、语义却不同，各自实现一遍迟早会漂移，所以两个真实调用方
    /// （`cli::pull` 的陈旧执行警告、`hooks::gc` 的删除前检查）都必须调用这一个方法，
    /// 不允许各自重写一份等价的 `matches!`。
    pub fn is_unconfirmed(self) -> bool {
        !matches!(self, Self::Succeeded | Self::Failed | Self::Canceled)
    }
}

/// 一次 client.after 尝试（`on` 恒为 `Client`，但类型上不写死——journal 的记录格式跟
/// runner.after 共用同一套形状是可能的，见 28 号 §四"client与runner共享…原语"，不在
/// 类型层面提前把 client.after 焊死成唯一消费者）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JournalEntry {
    pub on: HookOn,
    pub phase: HookPhase,
    /// `att_<序号>`，序号从 1 起、按（on, phase）各自独立计数——见 [`Journal::next_attempt_id`]。
    pub attempt_id: String,
    pub status: JournalStatus,
    /// 这次尝试对应的有效配置摘要（28 号 §三 `Context::plan_digest` 同一个概念/同一个值）——
    /// "配置与argv可冻结，脚本及解释器依赖不会自动冻结；journal标明这一边界"（28号原话），
    /// 这个字段就是那条边界的落地：它只钉住"配置有没有变"，钉不住"脚本内容有没有变"。
    pub plan_digest: String,
    /// 2026-09-08 复核（第二轮）F9："hash 不是计划快照"——`plan_digest` 只是一个哈希，
    /// 拿到它反推不出"这次到底跑的是什么脚本、什么 timeout"，人工排查/未来的
    /// `--resume-hooks` 展示都无能为力（原报告原话）。这里额外冻结一份实际生效的
    /// `HookSpec`——CLI 覆盖（`--hook`/`--append-hook`/`--no-hook`）应用之后、真正喂给
    /// 执行核 `run_hook` 的那一份，不是配置文件里声明的原始版本。`plan_digest` 继续
    /// 保留（仍然是"配置有没有变"的快速比对手段，不用整段反序列化比较两个 `HookSpec`），
    /// 这个字段补上"具体变成了什么"那一半。`Option` 是为了兼容这次改动之前写下的旧
    /// journal 文件——那些文件没有这个字段，`#[serde(default)]` 让它们如实反序列化成
    /// `None`（"这次尝试是在冻结快照这个能力加入之前记录的，没有更多信息"），不是报错，
    /// 也不是编一个假的占位值。
    #[serde(default)]
    pub frozen_spec: Option<HookSpec>,
    /// 2026-09-08 复核（第二轮）F9（续）："没有 artifact 摘要集合"——之前 journal 完全不
    /// 记录这次尝试实际处理了哪些产物，这份信息只活在 context.json（隔离目录下的临时
    /// 文件，可能已经被后续清理）里。这里把 `pull_result.artifacts` 的
    /// `(relativePath, digest)` 逐条摘要落进 journal——journal 因此能独立回答"这次到底
    /// 处理了哪些文件、期望是什么哈希"，不依赖隔离目录/临时 context 文件还在不在。
    /// 刻意存**逐条**摘要而不是把整个集合压成一个笼统的单一 digest：出问题时能直接看出
    /// 是哪一个文件的哪一个哈希对不上，不需要先有一份"正确"的摘要才能反推。同样
    /// `#[serde(default)]` 兼容旧文件，落成空 `Vec`。
    #[serde(default)]
    pub artifact_digests: Vec<ArtifactDigestEntry>,
    /// 已完成步骤的快照——不是"计划要跑几步"，是"实际跑到了第几步、结果是什么"。
    #[serde(default)]
    pub steps: Vec<StepResult>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// 单个产物在某次尝试里的摘要——[`JournalEntry::artifact_digests`] 的元素类型。
/// 跟 `hooks::context::ArtifactRef` 不是同一个类型：那个是 context.json 契约的一部分，
/// 字段集合（`id`/`path`/`kind`/`size`）比这里需要的多得多；journal 只关心"是哪个文件、
/// 期望什么哈希"这两样，不需要为了记一条日志把整个 `ArtifactRef` 复制一份进来。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactDigestEntry {
    pub relative_path: String,
    /// 跟 `ArtifactRef::digest` 同样的道理：client.after 阶段（"已验证"）必须有，这里
    /// 仍然留 `Option` 而不是直接 `String`，是因为这个类型本身不想替调用方做这个假设——
    /// 万一将来 runner.after 也复用 journal（见 `JournalEntry::on` 字段文档），那个阶段
    /// 的产物哈希本来就可能还没生成。
    pub digest: Option<String>,
}

/// 一个 job 的全部 client.after 尝试记录——**按 job_id 一个文件**，不是按 attempt 各自
/// 一个文件：恢复/查重（"这个槽有没有已成功的 attempt"）天然是"给定 job_id，看它这个槽
/// 的历史"，一个文件天然满足，不需要额外一层索引。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Journal {
    #[serde(default)]
    pub entries: Vec<JournalEntry>,
}

fn journal_path(project_root: &Path, job_id: &str) -> PathBuf {
    project_root.join(".forge").join("state").join("hooks").join(format!("{job_id}.json"))
}

fn lock_path(project_root: &Path, job_id: &str) -> PathBuf {
    project_root.join(".forge").join("state").join("hooks").join(format!("{job_id}.lock"))
}

fn attempt_number(attempt_id: &str) -> u32 {
    attempt_id.strip_prefix("att_").and_then(|s| s.parse().ok()).unwrap_or(0)
}

impl Journal {
    /// 文件不存在时返回一个空 journal（`Ok`，不是错误——"这个 job 从没在本机跑过
    /// client.after"是完全正常的状态，第一次执行都是从空 journal 开始的）。
    pub fn load(project_root: &Path, job_id: &str) -> io::Result<Journal> {
        let path = journal_path(project_root, job_id);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Journal::default()),
            Err(err) => Err(err),
        }
    }

    /// 原子写：先写临时文件再 rename。
    ///
    /// 🔴 2026-09-09 复核更正：这里**故意**没有跟 `state::WorkspaceState::save` 一样改用
    /// `crate::fs_atomic::write`（多写者各自唯一的临时文件名）——不是漏改，是这里的
    /// 固定 `{path}.json.tmp` 临时路径本来就不需要它。原因不是"路径按 job_id 分文件、
    /// 并发各自唯一"（那个理由不成立：两个进程处理**同一个** job_id 时目标路径完全相同），
    /// 而是**这个函数的全部生产调用点都先经过 [`try_lock_job`] 拿到这个 job 的独占
    /// flock 才会调用它**（见 `cli/pull.rs`、`hooks/gc.rs`）——同一时刻永远只有一个
    /// 进程在写这个文件，固定临时路径不会被第二个写者踩，`fs_atomic` 要解决的"多写者
    /// 撞同一个 tmp"问题在这里根本不会发生。判据：**下一个人看到这条注释，会不会以为
    /// "路径按 job_id 分文件就天然安全"、然后在没有锁保护的新调用点也这么写？**
    /// ⇒ 新增任何调用 `save()` 的路径，必须先确认自己也持有 `try_lock_job` 的锁，
    /// 不能只看"这个 job_id 的路径应该没人跟我抢"就跳过加锁。
    pub fn save(&self, project_root: &Path, job_id: &str) -> io::Result<()> {
        let path = journal_path(project_root, job_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).expect("Journal 的字段都是标准可派生类型，序列化不应失败");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// 某个槽（on+phase）最近一次尝试——按 attempt **序号**取最大的那条，不是按时间戳
    /// （时钟可能回拨；序号是本地严格递增的，见 `next_attempt_id`）。
    pub fn latest_attempt(&self, on: HookOn, phase: HookPhase) -> Option<&JournalEntry> {
        self.entries.iter().filter(|e| e.on == on && e.phase == phase).max_by_key(|e| attempt_number(&e.attempt_id))
    }

    /// 下一个 attempt_id：`att_<该槽已有数量+1>`，从 1 起。**按 (on, phase) 独立计数**——
    /// client.before 和 client.after 是两个槽，各自的 attempt 序号互不影响。
    pub fn next_attempt_id(&self, on: HookOn, phase: HookPhase) -> String {
        let max = self.entries.iter().filter(|e| e.on == on && e.phase == phase).map(|e| attempt_number(&e.attempt_id)).max().unwrap_or(0);
        format!("att_{}", max + 1)
    }

    /// 按 (on, phase, attempt_id) 三元组更新已有记录，或追加一条新的——调用方在同一次
    /// 尝试的不同阶段（pending→running→终态）反复调用，同一个 attempt_id 应该覆盖，
    /// 不是每次都追加出一条新记录。
    pub fn upsert(&mut self, entry: JournalEntry) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.on == entry.on && e.phase == entry.phase && e.attempt_id == entry.attempt_id) {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }
}

/// 独占本地这个 job 的 client.after 执行权的凭证——`Drop` 时释放，不提供显式 `unlock()`
/// （持锁期间调用方可能因为 `?` 提前返回，让 RAII 负责释放比要求每条错误路径都记得手动
/// 解锁更可靠）。
pub struct JobLock {
    _guard: fd_lock::RwLockWriteGuard<'static, std::fs::File>,
}

/// 尝试独占本地这个 job 的 client.after 执行权——"同一个job的本地恢复加锁，防两个前台
/// 同时执行"（28 号 §五.2）。**拿不到锁返回 `Ok(None)`，不是错误**：另一个前台正在处理
/// 同一个 job 是预期状态，调用方据此报"已有一个进程在处理这个 job"，不强行抢占、不阻塞
/// 等待（`try_write` 是非阻塞的）。
///
/// 锁文件本身内容不重要，`fd_lock` 只用它的 inode 做互斥——跟 `daemon::server::
/// run_with_paths` 同一手法。`Box::leak` 把 `RwLock<File>` 提升到 `'static`
/// 好让持锁凭证能带出函数：跟 `ide/file_sink.rs` 同一先例，不是内存泄漏的坏味道——
/// 一个 job 一把锁，一次 CLI 调用最多持有极少数几把，不是无界增长。
pub fn try_lock_job(project_root: &Path, job_id: &str) -> io::Result<Option<JobLock>> {
    let path = lock_path(project_root, job_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
    let lock: &'static mut fd_lock::RwLock<std::fs::File> = Box::leak(Box::new(fd_lock::RwLock::new(file)));
    match lock.try_write() {
        Ok(guard) => Ok(Some(JobLock { _guard: guard })),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project_root(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-hooks-journal-test-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_entry(phase: HookPhase, attempt_id: &str, status: JournalStatus) -> JournalEntry {
        JournalEntry {
            on: HookOn::Client,
            phase,
            attempt_id: attempt_id.to_string(),
            status,
            plan_digest: "sha256:test".into(),
            frozen_spec: None,
            artifact_digests: vec![],
            steps: vec![],
            created_at_ms: 1000,
            updated_at_ms: 1000,
        }
    }

    #[test]
    fn load_不存在的journal返回空_不是错误() {
        let root = temp_project_root("load-missing");
        let journal = Journal::load(&root, "job_missing").unwrap();
        assert_eq!(journal, Journal::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save再load往返不丢字段() {
        let root = temp_project_root("round-trip");
        let mut journal = Journal::default();
        journal.upsert(sample_entry(HookPhase::After, "att_1", JournalStatus::Succeeded));
        journal.save(&root, "job_x").unwrap();

        let back = Journal::load(&root, "job_x").unwrap();
        assert_eq!(back, journal);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-08 复核（第二轮）F9："hash 不是计划快照"——`frozen_spec`/`artifact_digests`
    /// 往返之后必须保持内容，不能只往返 `plan_digest` 这个哈希（那正是原报告点名的问题:
    /// 只存了摘要，读不出"这次到底跑的是什么"）。反证：如果实现漏掉了这两个新字段的
    /// 序列化/反序列化（比如忘了在某个 `JournalEntry` 构造点填它们，或者 `Deserialize`
    /// 没接住），这里会因为 `frozen_spec`/`artifact_digests` 变成 `None`/空而失败。
    #[test]
    fn save再load往返_保留冻结的hookspec与产物摘要_不只是plan_digest这个哈希() {
        let root = temp_project_root("round-trip-frozen");
        let spec = HookSpec { on: HookOn::Client, phase: HookPhase::After, script: vec![vec!["sh".into(), "-c".into(), "echo hi".into()]], plugin: None, action: None, timeout_secs: 30 };
        let mut entry = sample_entry(HookPhase::After, "att_1", JournalStatus::Succeeded);
        entry.frozen_spec = Some(spec.clone());
        entry.artifact_digests = vec![
            ArtifactDigestEntry { relative_path: "app.apk".into(), digest: Some("sha256:aaa".into()) },
            ArtifactDigestEntry { relative_path: "mapping.txt".into(), digest: None },
        ];
        let mut journal = Journal::default();
        journal.upsert(entry);
        journal.save(&root, "job_frozen").unwrap();

        let back = Journal::load(&root, "job_frozen").unwrap();
        assert_eq!(back.entries.len(), 1);
        let loaded = &back.entries[0];
        assert_eq!(loaded.frozen_spec.as_ref(), Some(&spec), "冻结的 HookSpec 必须原样往返，不能只剩下 plan_digest 这个哈希");
        assert_eq!(loaded.artifact_digests.len(), 2, "产物摘要必须逐条往返，不能被压缩成一个整体值");
        assert_eq!(loaded.artifact_digests[0].relative_path, "app.apk");
        assert_eq!(loaded.artifact_digests[0].digest.as_deref(), Some("sha256:aaa"));
        assert_eq!(loaded.artifact_digests[1].digest, None, "digest 缺失时如实是 None，不编造占位哈希");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反证 2026-09-08 复核 F9 的修复没有破坏向后兼容：这次改动**之前**写下的 journal
    /// 文件（磁盘上真实存在过的形状——没有 `frozenSpec`/`artifactDigests` 这两个字段）
    /// 必须仍然能被 `load` 成功读出来，新字段落成 `None`/空 `Vec`，不是解析报错。
    /// 直接手写这份"旧文件"的 JSON 字符串，不通过当前代码生成——如果通过当前代码生成
    /// 再删字段，测的就不是"旧文件"而是"我以为旧文件长什么样"。
    #[test]
    fn load_旧journal文件缺少frozen_spec与artifact_digests字段时_仍能正常读出且新字段为默认值() {
        let root = temp_project_root("load-legacy-no-frozen");
        let path = root.join(".forge").join("state").join("hooks");
        std::fs::create_dir_all(&path).unwrap();
        let legacy_json = r#"{
            "entries": [{
                "on": "client",
                "phase": "after",
                "attemptId": "att_1",
                "status": "succeeded",
                "planDigest": "sha256:legacy",
                "steps": [],
                "createdAtMs": 1000,
                "updatedAtMs": 1000
            }]
        }"#;
        std::fs::write(path.join("job_legacy.json"), legacy_json).unwrap();

        let journal = Journal::load(&root, "job_legacy").unwrap();
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].frozen_spec, None, "旧文件没有这个字段，应该落成 None，不是解析失败");
        assert_eq!(journal.entries[0].artifact_digests, Vec::new(), "旧文件没有这个字段，应该落成空 Vec，不是解析失败");
        assert_eq!(journal.entries[0].plan_digest, "sha256:legacy", "既有字段的读取不应该被这次改动影响");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn next_attempt_id_空journal从1开始_按on_phase独立计数() {
        let journal = Journal::default();
        assert_eq!(journal.next_attempt_id(HookOn::Client, HookPhase::After), "att_1");

        let mut journal = Journal::default();
        journal.upsert(sample_entry(HookPhase::After, "att_1", JournalStatus::Failed));
        journal.upsert(sample_entry(HookPhase::After, "att_2", JournalStatus::Failed));
        assert_eq!(journal.next_attempt_id(HookOn::Client, HookPhase::After), "att_3");
        // 反证：不同 phase（before）不该被 after 槽的 attempt 计数影响到——
        // 更笨的实现（全局共享一个计数器）会让这里错误地返回 att_3。
        assert_eq!(journal.next_attempt_id(HookOn::Client, HookPhase::Before), "att_1", "before 槽应该有自己独立的计数");
        // 这条测试纯粹操作内存里的 Journal，没有落盘，不需要临时目录清理。
    }

    #[test]
    fn latest_attempt_取序号最大的那条_不是最后插入的那条() {
        let mut journal = Journal::default();
        journal.upsert(sample_entry(HookPhase::After, "att_2", JournalStatus::Failed));
        journal.upsert(sample_entry(HookPhase::After, "att_1", JournalStatus::Succeeded));
        // 反证：如果实现是"数组最后一条"而不是"attempt 序号最大的一条"，这里会错误地
        // 返回 att_1（插入顺序上的最后一条），而不是 att_2（序号更大、更晚发生的尝试）。
        let latest = journal.latest_attempt(HookOn::Client, HookPhase::After).unwrap();
        assert_eq!(latest.attempt_id, "att_2");
    }

    #[test]
    fn upsert_同一个attempt再次写入是覆盖不是追加() {
        let mut journal = Journal::default();
        journal.upsert(sample_entry(HookPhase::After, "att_1", JournalStatus::Pending));
        journal.upsert(sample_entry(HookPhase::After, "att_1", JournalStatus::Running));
        journal.upsert(sample_entry(HookPhase::After, "att_1", JournalStatus::Succeeded));
        assert_eq!(journal.entries.len(), 1, "同一个 attempt_id 的多次状态转换不该在数组里堆出多条记录");
        assert_eq!(journal.entries[0].status, JournalStatus::Succeeded);
    }

    #[test]
    fn journal_status_is_terminal区分终态与过渡态() {
        assert!(!JournalStatus::Pending.is_terminal());
        assert!(!JournalStatus::Running.is_terminal());
        assert!(JournalStatus::Succeeded.is_terminal());
        assert!(JournalStatus::Failed.is_terminal());
        assert!(JournalStatus::Unknown.is_terminal());
        assert!(JournalStatus::Canceled.is_terminal());
    }

    /// 钉死 `is_terminal` 与 `is_unconfirmed` 在 `Unknown` 这一点上**必须不同**——
    /// 这正是 2026-09-09 复核发现的真实缺陷所在：`Unknown` 对 `is_terminal` 是 true
    /// （恢复逻辑不用再管它了），对 `is_unconfirmed` 必须是 true（删除前不能把它当安全）。
    /// 如果这条测试断言两者对 `Unknown` 给出相同结果，就说明有人把两个方法的实现改成
    /// 了等价的东西——那正是这条纪律要防的"两处判据各自漂移或被合并成一个"。
    #[test]
    fn journal_status_is_unconfirmed与is_terminal在unknown上必须给出相反结果() {
        assert!(JournalStatus::Unknown.is_terminal(), "反证前提：is_terminal 对 Unknown 必须是 true（恢复逻辑视角），否则下面的对比没有意义");
        assert!(JournalStatus::Unknown.is_unconfirmed(), "Unknown 必须被 is_unconfirmed 判定为不安全——它是'确认不了'，不是'已经确认安全'");
    }

    #[test]
    fn journal_status_is_unconfirmed把pending_running_unknown都当不安全_只有三个真终态算确认过() {
        assert!(JournalStatus::Pending.is_unconfirmed());
        assert!(JournalStatus::Running.is_unconfirmed());
        assert!(JournalStatus::Unknown.is_unconfirmed());
        assert!(!JournalStatus::Succeeded.is_unconfirmed());
        assert!(!JournalStatus::Failed.is_unconfirmed());
        assert!(!JournalStatus::Canceled.is_unconfirmed());
    }

    /// 核心并发属性：同一个 job 在本进程内不能被锁两次——这不是"两个不同进程"的测试
    /// （那需要真实多进程脚手架），但 flock 的互斥单位是"打开文件描述"不是"进程"，
    /// 同一进程两次独立 `open()` 同一把锁文件，第二次同样会撞上第一次的排他锁，
    /// 这条测试因此有真实判别力，不是只测了"函数能被调用两次"这种没有意义的形状。
    #[test]
    fn try_lock_job_同一个job第二次拿锁失败_释放后能再拿到() {
        let root = temp_project_root("lock");
        let first = try_lock_job(&root, "job_locked").unwrap();
        assert!(first.is_some(), "第一次应该拿到锁");

        let second = try_lock_job(&root, "job_locked").unwrap();
        assert!(second.is_none(), "同一个 job 被占用时，第二次尝试应该拿不到锁（不是阻塞等待）");

        drop(first);
        let third = try_lock_job(&root, "job_locked").unwrap();
        assert!(third.is_some(), "释放后应该能重新拿到锁");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn try_lock_job_不同job互不影响() {
        let root = temp_project_root("lock-independent");
        let a = try_lock_job(&root, "job_a").unwrap();
        let b = try_lock_job(&root, "job_b").unwrap();
        assert!(a.is_some());
        assert!(b.is_some(), "不同 job 的锁应该互相独立，不该被同一把锁挡住");
        let _ = std::fs::remove_dir_all(&root);
    }
}
