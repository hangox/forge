//! 磁盘水位回收的"执行"侧（#77）——docs/runner/01「磁盘水位回收（执行侧）」。
//!
//! 决策在 manager（心跳响应里的 `reclaimWanted`/`reclaimTargets`，是心跳这一刻现算的 LRU
//! 候选），runner 只做两件事：上报事实（`disk.rs::disk_stats`）、执行指令（本模块）。本模块
//! 就是把"执行"这一半从 `main.rs` 原先"只打一条 info 日志、不真删"补成"真正删除 workspace
//! 目录 + 清 git worktree 注册"的落点。
//!
//! # 安全边界（删文件不可逆，这里每一道闸都是有意为之，不是随手写）
//!
//! 0. **【2026-08-28 真机事故，跨端协议补丁】`workspace_tag` 曾经根本没进这个函数的参数
//!    列表**——manager 的 LRU 候选选出的是带 `workspaceTag` 的具体分片（一个 project 下
//!    可能有多个并存的 workspace，各自占自己的磁盘），但心跳响应载荷（`reclaimTargets`）
//!    当时只有 `{projectId, project}`，runner 这层只能用 `WsKey { workspace_tag: None }`
//!    兜底——而 `WorkspaceStore::dir_for`（`sync/mod.rs`）的退化规则是"tag 缺失就用
//!    `project` 名当分片"，于是 runner 去删 `ws/{project_id}/{project}/{project}/src`，
//!    而客户端从"决策 2：粘性维度收敛为 project"那次改动起，实际路径永远带着真实
//!    `workspaceTag` 分片——**那个退化路径根本不是真正占磁盘的那些目录，回收因此全程空转：
//!    manager 指令收到了、runner 也执行了、日志也打了"已删除"，但删的是一个从不存在的
//!    路径，磁盘一个字节都没释放**。真机实测：runner-pool-1（五台里盘最小最满，196G 盘只剩
//!    25% 空闲）的 workspace 实际占 25G，而这条空转链路当时正因为另一个字段名错位
//!    （`deviceId` vs `projectId`，manager 那半的 bug）持续解析失败，`reclaimWanted` 因此
//!    每次心跳都重发，形成"盘满 → 持续要求回收 → 回收全程空转 → 盘继续满"的自我强化循环，
//!    且**全程不报错**。现在 `workspace_tag` 是必填参数（跟协议 `required: workspaceTag`
//!    对齐，不是 `Option`），`WsKey` 永远带着真实分片，不再依赖 `dir_for` 的退化规则。
//! 1. **路径穿越校验**：`project_id`/`project`/`workspace_tag` 三个都要先过校验再拼
//!    路径——`dir_for` 会把它们原样拼进 `ws/{project_id}/{project}/{workspace_tag}`，
//!    恶意或打错的任何一段（`..`、内嵌 `/`）都能让删除目标逃出 `ws/{project_id}/` 之外。
//!    `project` 复用 `sync::validate_project_name`；`project_id`/`workspace_tag` 协议层
//!    各自有约束（`project_id` 是 `^prj_[A-Za-z0-9_-]+$`、`workspace_tag` 是
//!    `minLength: 1`，均见 `schema/HeartbeatResponse.json`），但 wire 反序列化（typify
//!    生成的新类型）不会复检这些 pattern，而这里要拿它们拼进删除路径，必须在本地再挡一手。
//! 2. **活跃构建不删**（`build_locked`）：正在跑的 job 其 workspace 永远不是回收目标——删它
//!    等于让构建在半路失去源码，产出无法解释的失败。这是 runner 唯一的本地安全闸（manager
//!    候选集已排除活跃 workspace，这里查第二次是纵深防御，见 manager/03「紧急模式改变的只是
//!    要不要等空闲，不是能不能删活跃的」）。
//! 3. **未过期 reservation 不删**：reservation 表示"源码被某个 job 冻结"，删掉会让"已经
//!    ready 的那份源码被悄悄改掉"（design/03「不变量 2·版本预留」）。过期视为没有——跟
//!    `api/sync.rs::has_active_reservation` 同一语义（不是裸 `is_some()`）。
//! 4. **删除在 `sync_lock` 内**：与 changeset/full/git-base/回收互相串行，后到者等待
//!    （docs/runner/04）。真正 `remove_dir_all` 放 `spawn_blocking`（IO 密集，docs/runner/01
//!    要点）。
//! 5. **`git worktree prune` 别忘**：workspace 的 `src/` 是 bare 仓库 `repos/{project}.git`
//!    的一个 worktree，`remove_dir_all` 只删了目录，bare 那边还残留 worktree 注册元数据，
//!    不 prune 的话下次 `worktree add` 到同一路径会因"已注册"报错。`git-base` 路径里有无条件
//!    prune 兜底，但这里主动清一次，不把自愈依赖全押给别的路径。加锁顺序：先 `sync_lock`
//!    后 `repo.lock`（跟 `api/git.rs` 的 `git-base` 一致，无反向持有链）。
//!
//! # 已知留白（如实标注，不是这批顺手能解决的）
//!
//! - **`report_workspace(bytes=0)` 没做**——`POST /v1/workspaces/report` 端点本身还没实现
//!   （`api/mod.rs` 文件头点名"后续批次"），manager 的 `workspaces` 表目前零写入方。所以删完
//!   workspace 后 manager 那边没有对应的"删行"，同一批 `reclaimTargets` 会在后续心跳被反复
//!   重发——本模块靠"目录已不存在 → 幂等跳过"吸收，不是数据损坏，是"manager 侧少了一次记账"。
//! - **per-job 日志/产物清单不跟着删**——`logs/{job_id}.log`、`{job_id}.artifacts.json`、
//!   `{job_id}.sync-files.json` 这些文件生命周期跟 workspace 走（docs 原文），但 runner 侧
//!   没有"workspace → job_id 列表"的索引，无法可靠反查该删哪些 job 文件；`exec/
//!   artifact_manifest.rs`/`sync_snapshot.rs` 文件头都点名过这个"workspace 回收落地时一并
//!   清理"的留白。这批先把核心（删 workspace 目录 + 清 worktree 注册）做掉。

use std::sync::atomic::Ordering;

use crate::exec::now_millis;
use crate::gitbase::{run_git_in, GitRepoStore, GIT_META_TIMEOUT};
use crate::sync::{validate_project_name, WorkspaceStore, WsKey};

/// 一次回收尝试的结果。只有 `Reclaimed` 表示"真的删了一个 workspace 目录"，调用方用它来
/// 落实"一次心跳周期只删一个 target"的 IO 预算；其余都是"没删"，详细原因见日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimOutcome {
    /// 成功删除了该 workspace 目录（含 `src/` + `manifest.json`/`workspace.json`）。
    Reclaimed,
    /// 跳过（未删除）：活跃构建 / 未过期 reservation / 名称不合法 / 目录本就不存在等。
    Skipped,
}

/// `project_id` 的防御性校验——协议层已有 pattern 约束，但 wire 反序列化不复检，而这里要拿
/// 它拼进删除路径，必须本地再挡一次路径穿越（跟 `validate_project_name` 同一个理由）。
fn validate_project_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("project_id 不能为空".to_string());
    }
    if id.contains('/') || id.contains('\\') {
        return Err("project_id 不能包含路径分隔符".to_string());
    }
    if id == "." || id == ".." {
        return Err("project_id 不能是 . 或 ..".to_string());
    }
    Ok(())
}

/// `workspace_tag` 的防御性校验——协议层只有 `minLength: 1`，没有路径安全相关的 pattern
/// （跟 `project_id` 的 `^prj_...$` 不同），必须在本地补上跟 `project_id`/`project` 同等级的
/// 路径穿越检查，否则一个恶意/打错的 `workspaceTag`（`..`、内嵌 `/`）就能让删除目标逃出
/// `ws/{project_id}/{project}/` 之外。
fn validate_workspace_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty() {
        return Err("workspace_tag 不能为空".to_string());
    }
    if tag.contains('/') || tag.contains('\\') {
        return Err("workspace_tag 不能包含路径分隔符".to_string());
    }
    if tag == "." || tag == ".." {
        return Err("workspace_tag 不能是 . 或 ..".to_string());
    }
    Ok(())
}

/// 执行一次回收：校验 → 拿锁 → 双保险复查 → 删目录 → prune worktree。
///
/// `workspace_tag` 是必填参数（不是 `Option`）——见本文件头部「安全边界 0」：早期版本这里
/// 用 `WsKey { workspace_tag: None }`，`dir_for` 退化成用 `project` 名当分片，删的从来不是
/// 真实占磁盘的那个目录，回收全程空转。调用方（`main.rs`）必须从 `reclaimTargets` 拿到真实
/// `workspaceTag` 传进来，不允许在这一层再造一个"缺省值"掩盖问题。
pub async fn reclaim_workspace(
    store: &WorkspaceStore,
    git_repos: &GitRepoStore,
    project_id: &str,
    project: &str,
    workspace_tag: &str,
) -> ReclaimOutcome {
    // ① 路径穿越校验——删文件不可逆，先挡最危险的一层。
    if let Err(reason) = validate_project_id(project_id) {
        tracing::warn!(project_id, project, workspace_tag, reason, "磁盘回收：project_id 不合法，拒绝删除");
        return ReclaimOutcome::Skipped;
    }
    if let Err(reason) = validate_project_name(project) {
        tracing::warn!(project_id, project, workspace_tag, reason, "磁盘回收：project 名不合法，拒绝删除");
        return ReclaimOutcome::Skipped;
    }
    if let Err(reason) = validate_workspace_tag(workspace_tag) {
        tracing::warn!(project_id, project, workspace_tag, reason, "磁盘回收：workspace_tag 不合法，拒绝删除");
        return ReclaimOutcome::Skipped;
    }

    // 同一个 key 拿到的必须是同一把 `sync_lock`（`get_or_create` 保证），否则跟同步/构建
    // 互斥无从谈起。不做磁盘 IO，目录是否真的存在下面再单独看。
    let ws = store
        .get_or_create(WsKey {
            project_id: project_id.to_string(),
            project: project.to_string(),
            workspace_tag: Some(workspace_tag.to_string()),
        })
        .await;

    // ② 快速预检 build_locked（不拿锁，先看个大概；真正的判定在锁内再查一次）。
    if ws.build_locked.load(Ordering::Relaxed) {
        tracing::warn!(
            project_id,
            project,
            workspace_tag,
            "磁盘回收：workspace 有活跃构建，跳过（manager 本不该下这个指令，本地纵深防御）"
        );
        return ReclaimOutcome::Skipped;
    }

    // ③ 拿 sync_lock：与 changeset/full/git-base/回收串行，后到者等待。
    let _ws_guard = ws.sync_lock.lock().await;

    // ④ 锁内再查一次 build_locked——②（预检）到③（拿锁）之间可能有 job 已经 `lock_for_build`
    //（`lock_for_build` 不拿 sync_lock，靠这里复查抓到）。拿锁之后才冒头的新 job 到不了
    // `lock_for_build`：它的 sync/reserve 都要先拿 sync_lock（被这里卡住），只剩"已经 reserve
    // 完、还没 lock_for_build"的中间态，由下面的 ⑤ reservation 检查挡住。
    if ws.build_locked.load(Ordering::Relaxed) {
        tracing::warn!(project_id, project, workspace_tag, "磁盘回收：拿锁后复查发现活跃构建，跳过");
        return ReclaimOutcome::Skipped;
    }

    // ⑤ 未过期 reservation 不删。读失败（workspace.json 损坏/IO 错误）时保守跳过——删文件不可逆，
    // 读不到 reservation 状态就默认"可能有预留"，不赌它没有。文件缺失走 `WorkspaceMeta::load`
    // 的 uninitialized 分支（Ok + reservation=None），不会落到这里。
    let meta = match ws.load_meta().await {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(error = %err, dir = %ws.dir.display(), "磁盘回收：读 workspace.json 失败，保守跳过（无法确认无 reservation）");
            return ReclaimOutcome::Skipped;
        }
    };
    if let Some(r) = &meta.reservation
        && !r.is_expired(now_millis() as i64)
    {
        tracing::info!(
            project_id,
            project,
            workspace_tag,
            reservation_id = r.reservation_id,
            "磁盘回收：workspace 有未过期 reservation，跳过"
        );
        return ReclaimOutcome::Skipped;
    }

    // ⑥ 目录是否存在——不存在就是"已回收过"，幂等跳过，不再往下删。
    if !ws.dir.exists() {
        return ReclaimOutcome::Skipped;
    }

    // ⑦ 真正删除（IO 密集，放 spawn_blocking，docs/runner/01 要点）。删除动作本身持 sync_lock，
    // 所以跟同一 workspace 的同步/git-base 互斥；跟构建的互斥由 build_locked 保证。
    // dir 在删除前先打进日志：这是团队验收标准"回收现在到底删掉了什么"的唯一凭证——判据是
    // 日志里能看出真实路径，不是"代码传对了参数"。
    let dir = ws.dir.clone();
    tracing::info!(project_id, project, workspace_tag, dir = %dir.display(), "磁盘回收：开始删除 workspace 目录");
    let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await;
    match removed {
        Ok(Ok(())) => {
            tracing::info!(project_id, project, workspace_tag, dir = %ws.dir.display(), "磁盘回收：已删除 workspace 目录");
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, dir = %ws.dir.display(), "磁盘回收：删除 workspace 目录失败");
            return ReclaimOutcome::Skipped;
        }
        Err(err) => {
            tracing::warn!(error = %err, dir = %ws.dir.display(), "磁盘回收：删除任务 panic/被取消");
            return ReclaimOutcome::Skipped;
        }
    }

    // ⑧ 清 bare 仓库里的 worktree 注册。best-effort：目录已删这个事实已经达成，prune 失败
    // 会被下次 git-base 的无条件 prune 自愈，这里只记日志不改变结果。
    prune_worktree(git_repos, project).await;

    ReclaimOutcome::Reclaimed
}

/// `git worktree prune`：best-effort。调用方已持有 `sync_lock`，这里再拿 `repo.lock`
/// （锁序：sync_lock → repo.lock，跟 `api/git.rs` 的 git-base 一致）。
async fn prune_worktree(git_repos: &GitRepoStore, project: &str) {
    let repo = git_repos.get_or_create(project).await;
    let _repo_guard = repo.lock.lock().await;
    if !repo.dir.exists() {
        // 这个 project 从没走过 git-base，没有 bare 仓库，自然没有 worktree 可 prune。
        return;
    }
    if let Err(err) = run_git_in(&repo.dir, &["worktree", "prune"], GIT_META_TIMEOUT).await {
        tracing::warn!(
            error = %err,
            repo = %repo.dir.display(),
            "磁盘回收：worktree prune 失败（目录已删，prune 只是清 bare 侧注册，失败可被下次 git-base 的无条件 prune 自愈）"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{Reservation, WorkspaceMeta};

    fn temp_root(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-runner-test-reclaim-{name}-{}-{id}", std::process::id()))
    }

    fn stores(root: &std::path::Path) -> (WorkspaceStore, GitRepoStore) {
        (WorkspaceStore::new(root.to_path_buf()), GitRepoStore::new(root.to_path_buf()))
    }

    /// 默认测试用 tag——绝大多数测试不关心 tag 本身的值，只关心"传了什么就该删什么"，
    /// 统一用这个常量避免每个测试各写一个、失去可比性。
    const TAG: &str = "wst_reclaimtest0001";

    async fn make_workspace(store: &WorkspaceStore, project_id: &str, project: &str, workspace_tag: &str) -> std::path::PathBuf {
        let ws = store
            .get_or_create(WsKey {
                project_id: project_id.to_string(),
                project: project.to_string(),
                workspace_tag: Some(workspace_tag.to_string()),
            })
            .await;
        tokio::fs::create_dir_all(ws.dir.join("src")).await.unwrap();
        tokio::fs::write(ws.dir.join("manifest.json"), "{}").await.unwrap();
        ws.dir.clone()
    }

    #[tokio::test]
    async fn refuses_project_with_path_traversal() {
        let root = temp_root("traversal");
        let (store, git) = stores(&root);
        // project="../escape_target" 会解析到 `{root}/ws/escape_target/{TAG}`（逃出 device
        // 子目录）。造一个真实存在、带哨兵文件的目录——若 project 名校验被去掉，reclaim 会真的
        // 删掉它，这条测试必须失败（reviewer revert-then-confirm 实测过旧版"指向不存在目录"是
        // 空转，这是加固后的版本：指向真实存在的目录，哨兵不消失才证明校验生效）。
        let escape_leaf = root.join("ws").join("escape_target").join(TAG);
        tokio::fs::create_dir_all(&escape_leaf).await.unwrap();
        let sentinel = escape_leaf.join("sentinel.txt");
        tokio::fs::write(&sentinel, b"keep").await.unwrap();
        // 补上中间 device 目录——`../escape_target` 走真实内核路径解析，`prj_reclaim0000001`
        // 这个中间段必须存在，否则 ENOENT、revert 场景会落到"目录不存在→幂等跳过"，测不出
        // 校验被去掉的效果。
        tokio::fs::create_dir_all(root.join("ws").join("prj_reclaim0000001")).await.unwrap();

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000001", "../escape_target", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Skipped, "含路径穿越的 project 名必须被拒绝");
        assert!(sentinel.exists(), "路径穿越的删除目标（ws/escape_target/{TAG}）绝不能被删掉");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refuses_project_id_with_path_traversal() {
        let root = temp_root("project-id-traversal");
        let (store, git) = stores(&root);
        // project_id=".." 会解析到 `{root}/ws/../proj/{TAG}` = `{root}/proj/{TAG}`（逃出
        // ws/）。造一个真实存在、带哨兵文件的目录——若 project_id 校验被去掉，reclaim 会真的
        // 删掉它。先补上 `ws` 这个中间段：`../proj` 走真实内核路径解析，`ws` 必须存在，否则
        // ENOENT、revert 场景会落到"目录不存在→幂等跳过"，测不出校验被去掉的效果。
        tokio::fs::create_dir_all(root.join("ws")).await.unwrap();
        let escape_leaf = root.join("proj").join(TAG);
        tokio::fs::create_dir_all(&escape_leaf).await.unwrap();
        let sentinel = escape_leaf.join("sentinel.txt");
        tokio::fs::write(&sentinel, b"keep").await.unwrap();

        let outcome = reclaim_workspace(&store, &git, "..", "proj", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Skipped);
        assert!(sentinel.exists(), "project_id 穿越的删除目标（root/proj/{TAG}）绝不能被删掉");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refuses_workspace_tag_with_path_traversal() {
        let root = temp_root("tag-traversal");
        let (store, git) = stores(&root);
        // workspace_tag="../escape_target" 会解析到 `{root}/ws/prj_reclaim0000010/escape_target`
        // （逃出 project 子目录）。跟 project/project_id 的两条穿越测试同一个套路：造真实存在、
        // 带哨兵文件的目录，证明校验真的挡住了，不是"目录不存在→空转"的假阳性。
        let escape_target = root.join("ws").join("prj_reclaim0000010").join("proj").join("escape_target");
        tokio::fs::create_dir_all(&escape_target).await.unwrap();
        let sentinel = escape_target.join("sentinel.txt");
        tokio::fs::write(&sentinel, b"keep").await.unwrap();

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000010", "proj", "../escape_target").await;
        assert_eq!(outcome, ReclaimOutcome::Skipped, "含路径穿越的 workspace_tag 必须被拒绝");
        assert!(sentinel.exists(), "workspace_tag 穿越的删除目标绝不能被删掉");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【核心回归测试，对应跨端协议补丁修的那个真机事故】
    /// 旧代码在 `WsKey { workspace_tag: None }` 时，`dir_for` 会退化成"用 project 名当分片"
    /// ——这条测试同时造出「真实 workspace（带 tag 的路径）」和「旧退化路径（tag=project 名）」
    /// 两个目录，验证 `reclaim_workspace` 传入真实 `workspace_tag` 后，删的是前者，
    /// 不是后者。若这条测试在改动前跑（`reclaim_workspace` 还没有 `workspace_tag` 参数、
    /// `WsKey` 仍固定传 `workspace_tag: None`），它会失败：真实路径不会被删，退化路径也不会被
    /// 删（因为 project_id/project 都对得上，删的还是退化路径，而不是这里造的"真实路径"）。
    #[tokio::test]
    async fn reclaims_the_real_tagged_workspace_not_the_legacy_fallback_path() {
        let root = temp_root("tag-vs-fallback");
        let (store, git) = stores(&root);
        let project_id = "prj_reclaim0000011";
        let project = "proj";

        // 真实 workspace：project_id/project/{TAG}。
        let real_ws = store
            .get_or_create(WsKey {
                project_id: project_id.to_string(),
                project: project.to_string(),
                workspace_tag: Some(TAG.to_string()),
            })
            .await;
        tokio::fs::create_dir_all(real_ws.dir.join("src")).await.unwrap();
        tokio::fs::write(real_ws.dir.join("manifest.json"), "{}").await.unwrap();

        // 旧退化路径：project_id/project/project（tag 缺失时 dir_for 用 project 名当分片，
        // 即 `WsKey { workspace_tag: None }` 实际落到的目录）。真机上这条路径从不存在，这里
        // 造一个哨兵文件模拟它——如果回收误删了它，说明修复没生效，还在删错目标。
        let fallback_ws = store
            .get_or_create(WsKey { project_id: project_id.to_string(), project: project.to_string(), workspace_tag: None })
            .await;
        tokio::fs::create_dir_all(&fallback_ws.dir).await.unwrap();
        let fallback_sentinel = fallback_ws.dir.join("sentinel-do-not-touch.txt");
        tokio::fs::write(&fallback_sentinel, b"legacy fallback path, not a real workspace").await.unwrap();

        assert_ne!(real_ws.dir, fallback_ws.dir, "前提：tag 路径与旧 fallback 路径必须是两个不同目录，否则这条测试测不出东西");

        let outcome = reclaim_workspace(&store, &git, project_id, project, TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Reclaimed);
        assert!(!real_ws.dir.exists(), "带真实 tag 的 workspace 目录应该被删除——这才是真正占磁盘的那个");
        assert!(fallback_sentinel.exists(), "旧退化路径（tag=project 名）不是真实 workspace，回收绝不能碰它");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn skips_workspace_with_active_build() {
        let root = temp_root("active-build");
        let (store, git) = stores(&root);
        let dir = make_workspace(&store, "prj_reclaim0000002", "proj", TAG).await;
        let ws = store
            .get_or_create(WsKey { project_id: "prj_reclaim0000002".into(), project: "proj".into(), workspace_tag: Some(TAG.into()) })
            .await;
        let _guard = ws.lock_for_build();

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000002", "proj", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Skipped);
        assert!(dir.exists(), "有活跃构建的 workspace 不应被删除");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn skips_workspace_with_unexpired_reservation() {
        let root = temp_root("reserved");
        let (store, git) = stores(&root);
        let dir = make_workspace(&store, "prj_reclaim0000003", "proj", TAG).await;
        let ws = store
            .get_or_create(WsKey { project_id: "prj_reclaim0000003".into(), project: "proj".into(), workspace_tag: Some(TAG.into()) })
            .await;
        let meta = WorkspaceMeta {
            sync_rules_hash: Some("sha256:test".to_string()),
            exclude: vec![],
            reservation: Some(Reservation {
                reservation_id: "rsv_reclaimtest000".to_string(),
                job_id: "job_x".to_string(),
                manifest_version: 1,
                expires_at_ms: now_millis() as i64 + 60_000, // 1 分钟后才过期
            }),
            pending_sync_steps: Vec::new(),
            pending_sync_steps_truncated: false,
            ..Default::default()
        };
        meta.store(&ws.dir, &crate::ownership::WorkspaceOwner::default()).await.unwrap();

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000003", "proj", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Skipped);
        assert!(dir.exists(), "有未过期 reservation 的 workspace 不应被删除");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reclaims_idle_workspace() {
        let root = temp_root("idle");
        let (store, git) = stores(&root);
        let dir = make_workspace(&store, "prj_reclaim0000004", "proj", TAG).await;

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000004", "proj", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Reclaimed);
        assert!(!dir.exists(), "workspace 目录应该被删除");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn already_absent_is_idempotent_skip() {
        let root = temp_root("absent");
        let (store, git) = stores(&root);

        // 从未创建过这个 workspace——目录不存在，幂等跳过，不报错、不 panic。
        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000005", "never_existed", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Skipped);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【qa 最担心的边界】`remove_dir_all` 绝不能顺着 symlink 删到 workspace 目录之外。
    /// std 的语义是"只删链接、不追目标"，这里用真实 symlink 钉死：workspace 里放一个指向
    /// 目录外 `outside-important` 的链接，回收后目录外的内容必须原样还在。
    #[tokio::test]
    async fn does_not_follow_symlinks_out_of_the_workspace() {
        let root = temp_root("symlink");
        let outside = root.join("outside-important");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        let precious = outside.join("precious.txt");
        tokio::fs::write(&precious, b"keep me").await.unwrap();

        let (store, git) = stores(&root);
        let ws = store
            .get_or_create(WsKey { project_id: "prj_reclaim0000006".into(), project: "proj".into(), workspace_tag: Some(TAG.into()) })
            .await;
        tokio::fs::create_dir_all(ws.dir.join("src")).await.unwrap();
        tokio::fs::write(ws.dir.join("manifest.json"), "{}").await.unwrap();
        std::os::unix::fs::symlink(&outside, ws.dir.join("src").join("escape-link")).unwrap();

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000006", "proj", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Reclaimed);
        assert!(!ws.dir.exists(), "workspace 目录应该被删除");
        assert!(precious.exists(), "symlink 指向的目录外内容绝不能被 remove_dir_all 顺着删掉");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【qa 补充的更刁边缘】`ws/{device_id}/{project}` 这个"目录"**本身**就是指向
    /// workspace_root 之外的 symlink。`remove_dir_all` 对顶层路径用 `symlink_metadata`（不追
    /// 最终组件）判断出它是 symlink 后只 `remove_file` 删链接、不追目标——这里用实测钉死，
    /// 不靠 std 文档记忆。
    #[tokio::test]
    async fn does_not_follow_a_workspace_directory_that_is_itself_a_symlink() {
        let root = temp_root("symlink-dir");
        let outside = root.join("outside-real");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        let precious = outside.join("precious.txt");
        tokio::fs::write(&precious, b"keep me").await.unwrap();

        let (store, git) = stores(&root);
        let ws = store
            .get_or_create(WsKey { project_id: "prj_reclaim0000009".into(), project: "proj".into(), workspace_tag: Some(TAG.into()) })
            .await;
        // 让 `ws/{project_id}/{project}/{tag}` 这个 leaf 本身是 symlink（指向目录外）。
        tokio::fs::create_dir_all(ws.dir.parent().unwrap()).await.unwrap();
        std::os::unix::fs::symlink(&outside, &ws.dir).unwrap();

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000009", "proj", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Reclaimed);
        assert!(precious.exists(), "ws 目录本身是 symlink 时，remove_dir_all 绝不能顺着删到目录外");
        assert!(std::fs::symlink_metadata(&ws.dir).is_err(), "symlink 链接本身应该被删掉");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【qa 第 3 点】workspace.json 损坏时（load_meta Err），应该保守跳过而不是删除——
    /// 读不到 reservation 状态就默认"可能有预留"，不赌它没有。
    #[tokio::test]
    async fn skips_when_workspace_meta_is_corrupt() {
        let root = temp_root("corrupt-meta");
        let (store, git) = stores(&root);
        let dir = make_workspace(&store, "prj_reclaim0000007", "proj", TAG).await;
        tokio::fs::write(dir.join("workspace.json"), b"{ not valid json").await.unwrap();

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000007", "proj", TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Skipped);
        assert!(dir.exists(), "workspace.json 损坏时应该保守跳过，不赌它没有 reservation");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【qa 第 4 点】删完 workspace 后，`git worktree prune` 要真的清掉 bare 仓库里那条
    /// worktree 注册——用真实 bare 仓库 + 真实 worktree 验证，不是单测里那个空 GitRepoStore。
    #[tokio::test]
    async fn prune_removes_stale_worktree_registration_after_delete() {
        let root = temp_root("prune");
        let (store, git) = stores(&root);
        let project = "proj";

        // 造一个真实 bare 仓库：先建一个带 commit 的 source repo，再 clone --bare。
        let seed = root.join("seed-src");
        tokio::fs::create_dir_all(&seed).await.unwrap();
        crate::gitbase::run_git_in(&seed, &["init", "-q"], GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&seed, &["config", "user.email", "t@e.st"], GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&seed, &["config", "user.name", "t"], GIT_META_TIMEOUT).await.unwrap();
        tokio::fs::write(seed.join("a.txt"), b"v1").await.unwrap();
        crate::gitbase::run_git_in(&seed, &["add", "a.txt"], GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&seed, &["commit", "-q", "-m", "c1"], GIT_META_TIMEOUT).await.unwrap();

        let repo_dir = root.join("repos").join(format!("{project}.git"));
        crate::gitbase::run_git(&["clone", "-q", "--bare", &seed.display().to_string(), &repo_dir.display().to_string()], GIT_META_TIMEOUT)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&seed);

        // 建 workspace 目录并 worktree add 到 ws/{project_id}/{project}/{tag}/src。
        let ws = store
            .get_or_create(WsKey { project_id: "prj_reclaim0000008".into(), project: project.into(), workspace_tag: Some(TAG.into()) })
            .await;
        tokio::fs::create_dir_all(&ws.dir).await.unwrap();
        let src = ws.dir.join("src");
        crate::gitbase::run_git_in(&repo_dir, &["worktree", "add", "--detach", &src.display().to_string(), "HEAD"], GIT_META_TIMEOUT)
            .await
            .unwrap();

        let before = crate::gitbase::run_git_in(&repo_dir, &["worktree", "list", "--porcelain"], GIT_META_TIMEOUT).await.unwrap();
        assert!(before.contains(&src.display().to_string()), "回收前 worktree 应该已注册");

        let outcome = reclaim_workspace(&store, &git, "prj_reclaim0000008", project, TAG).await;
        assert_eq!(outcome, ReclaimOutcome::Reclaimed);
        assert!(!ws.dir.exists(), "workspace 目录应该被删除");

        let after = crate::gitbase::run_git_in(&repo_dir, &["worktree", "list", "--porcelain"], GIT_META_TIMEOUT).await.unwrap();
        assert!(!after.contains(&src.display().to_string()), "回收后 worktree 注册应该被 prune 清掉");

        let _ = std::fs::remove_dir_all(&root);
    }
}
