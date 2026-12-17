//! `POST /v1/sync/:project/git-bundle` 的接收与应用（docs/runner/04「git bundle 的接收与
//! 应用」）。runner 落临时文件 → `git bundle verify` → `git fetch` 进临时 ref 命名空间 →
//! 校验通过才 `git update-ref refs/forge/{project_id}`（真正被信任的指针）。
//!
//! 【2026-10-08 事故后的多槽恢复】上面这条 `refs/forge/{project_id}` 是 **project 级单槽**，
//! 一个 project 只有一个槽位，谁最后 push 谁覆盖它。原始设计（docs/runner/01:160、
//! 02:231 的双 device ref 示例）是**按客户端分槽**，`e64f641d`（2026-08-25 身份模型改造收口）
//! 把它收窄成 project 维度；2026-10-08 runner-pool-2 双向各烧约 5GiB 全量就是这个收窄的后果——
//! 另一条路径推上来的 tip 被覆盖成孤儿对象，gc 掉了，下一次协商找不到基线只能推全量自包含
//! bundle。现在补回**每个 workspace 一个自己的槽位**：
//! `refs/forge/ws/{project_id}/{workspace_tag}`，与 legacy 的 `refs/forge/{project_id}`
//! **并存**（后者保持原样不动，老 client 和其它读取方零影响）。客户端协商只看 ref 的
//! **值**（commit sha）不看名字（`forge-client/src/gitlocal/bundle.rs::known_locally` 遍历
//! `remote_tips.values()`），所以这个改动对协议/schema/manager/client 全部是零影响。
//!
//! ⚠️ **槽位为什么是 `refs/forge/ws/{project_id}/{tag}` 而不是 `refs/forge/{project_id}/{tag}`**：
//! 已有 runner 上 `refs/forge/{project_id}` 是一个 **loose ref 文件**，再想在同名路径下建
//! 目录层级（`refs/forge/prj_x/wst_y`）会触发 git 的 D/F 冲突（文件与目录同名），`update-ref`
//! 会被直接拒绝。加 `ws/` 这一层前缀后，槽位路径的首段永远固定是 `ws`，而 project_id 按
//! 约定形如 `prj_*`，两者不可能撞名，冲突从根上消除。
//!
//! ⚠️ **这个槽位的粒度是「工作目录」，不是「客户端」——别对它抱过高预期**：`workspace_tag`
//! 由客户端按工作目录路径派生（`forge-client/src/state.rs:65` 的 `workspace_tag_for`，
//! `wst_<路径哈希前 12 位>`），所以**两台机器上同一个绝对路径的工作目录会算出同一个 tag**，
//! 它们推送时仍会写进同一个槽位、互相覆盖——即本项目原来的「按客户端分槽」意图只恢复了一半。
//! 影响有界（只是退化回修复前那种基线丢失、下一次协商变大，**不会更糟**），且真正的修法是
//! 把 capability 的 `client_endpoint_id` 穿进 `RequestIdentity` 组复合键，属协议层改动，
//! 超出本次"runner 单点最小修复"的范围。**方向与证据链见待办：跨机同路径撞槽**（`docs/todo/`
//! 搜「撞槽」）。在有那套复合键之前，**不要把这里的多槽当成"每台客户端各一个"**。
//!
//! 【协议层发现，实测验证，不是猜的】docs/runner/04 原文的接收步骤③写的是
//! `git fetch <file> 'refs/*:refs/bundle-tmp/*'`（glob 式 refspec）。但 client/03 原文的
//! 打包命令是 `git bundle create out.bundle HEAD --not <T'>`——`git bundle create <file> HEAD`
//! 这个调用方式，bundle 内部记录的 endpoint 名字**就是字面的 `HEAD`**（`git bundle list-heads`
//! 可以验证），不在 `refs/` 命名空间下。真实跑一遍会发现：`refs/*:refs/bundle-tmp/*` 这条
//! glob 式 refspec 的**源端**匹配不上字面的 `HEAD`，`fetch` 命令本身不报错，但**什么都不会
//! 被拉进来**（`for-each-ref` 之后是空的）。改成显式映射 `HEAD:refs/bundle-tmp/tip` 实测
//! 有效——这也顺带简化了"tip 怎么取"：不需要遍历 `refs/bundle-tmp/*` 再猜哪个是 tip，
//! 直接 `rev-parse refs/bundle-tmp/tip` 就是它。**这个偏离是必要的，不是两种写法都行选了
//! 另一种**——已经把这条发现和验证过程报给 team-lead，docs/runner/04 的原文字面写法预计
//! 会被更新，这里先按实测有效的写法实现。
//!
//! 【`{ws}/.bundle-incoming` 里的 `{ws}` 如何理解】docs 原文写的是 `{ws}/.bundle-incoming`，
//! 但 git-bundle 这个端点按设计（team-lead 已确认）**不摸任何具体 workspace**——它只碰
//! project 级共享的 bare 仓库，不知道也不需要知道"哪个 workspace"。这里把临时文件放在
//! bare 仓库目录本身（`{repo_dir}/.bundle-incoming`）——bare 仓库就是一个普通目录，放
//! git 不认识的文件它会忽略，跟"临时产物应该跟它所属的操作在同一个目录树里"这个原则一致，
//! 判断这处 `{ws}` 是文档从 full-tar 那节复制过来时的笔误，不是字面要求。

use std::marker::Unpin;
use std::path::Path;

use anyhow::Result;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

#[derive(Debug)]
pub enum ApplyError {
    /// docs/runner/02「422 BUNDLE_INVALID：git bundle verify 失败（前提对象缺失）」。
    /// `fetch` 阶段的失败也归进这里——verify 通过之后 fetch 还失败，同样是"这份 bundle
    /// 有问题，client 该退化重推"的语义，协议没有为这种情况单开一个码。
    Invalid { message: String },
    Io(anyhow::Error),
}

#[derive(Debug)]
pub struct ApplyOutcome {
    pub tip: String,
}

const TMP_REF: &str = "refs/bundle-tmp/tip";
const INCOMING_FILE: &str = ".bundle-incoming";

/// per-workspace 槽位 ref 里 tag 组件的长度上限。正常形态是 `wst_` + 12 位哈希
/// （`forge-client/src/state.rs::workspace_tag_for`），64 绰绰有余；设限防的是把一条超长 ref
/// 整条打进 warn 日志（噪声、难读），不是 git 自身的限制。
const MAX_REF_COMPONENT_LEN: usize = 64;

/// 调用前提：调用方已持有该 repo 的 `GitRepo::lock`（跟 `refs::list_refs` 同一个模式）。
/// `body` 是流式读入的 bundle 字节（`body_length` 是总长，用于 fetch 超时换算），**不整读内存**
/// ——10GiB 级全量 git history 的 bundle 若整块缓冲会 OOM，这里分块落 `.bundle-incoming`。
///
/// `owner`：应用成功后对 bare 仓库整棵 `chown_tree` 收口——fetch 写入的 objects/refs 属主
/// 是 runner 进程，而 bare 仓库是容器内 git 的读取对象（见 `refs.rs` 文档注释），root 属主
/// 会让容器内 git 报 dubious ownership。bundle apply 是低频操作（首次/新历史），整树 walk
/// 的代价可接受。
///
/// `workspace_tag`：来自 `RequestIdentity`，用来给这次推送登记一个 **per-workspace 槽位 ref**
/// （见模块头「多槽恢复」）。Iroh 生产路径由 capability 携带、通常是 `Some`；HTTP 旧路径
/// （`api/git.rs`）构造 `RequestIdentity` 时填 `None`，退化为只写 legacy project 级 ref 的
/// 单槽行为——不是错误，只是那条路径没有 workspace 维度可登记。
pub async fn apply_bundle<R: AsyncRead + Unpin>(
    repo_dir: &Path,
    body_length: u64,
    mut body: R,
    project_id: &str,
    workspace_tag: Option<&str>,
    owner: &crate::ownership::WorkspaceOwner,
) -> Result<ApplyOutcome, ApplyError> {
    let incoming = repo_dir.join(INCOMING_FILE);

    // 【自愈，跟 full.rs 处理 .incoming/ 是同一个模式】不指望上一次请求（可能被 kill 在
    // 步骤⑤清理之前）自己清干净——每次请求开始时先清场，而不是只在成功路径的末尾清理。
    // 这里清理两样东西：上次可能残留的临时 bundle 文件、上次可能残留的临时 ref（fetch
    // 阶段被 kill 时会留下）。真正被信任的 `refs/forge/{project_id}` 只在最后一步才写，
    // 这两样残留不会污染它。
    let _ = tokio::fs::remove_file(&incoming).await;
    let _ = super::run_git_in(repo_dir, &["update-ref", "-d", TMP_REF], super::GIT_META_TIMEOUT).await;

    // ① 流式落盘（分块读 body、分块写临时文件，不整块驻留内存）。
    let mut file = tokio::fs::File::create(&incoming).await.map_err(|e| ApplyError::Io(e.into()))?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = body.read(&mut buf).await.map_err(|e| ApplyError::Io(e.into()))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).await.map_err(|e| ApplyError::Io(e.into()))?;
    }
    file.flush().await.map_err(|e| ApplyError::Io(e.into()))?;
    drop(file);

    // ② verify——前提对象是否都在 bare 里。
    if let Err(err) = super::run_git_in(repo_dir, &["bundle", "verify", &incoming.display().to_string()], super::GIT_META_TIMEOUT).await {
        let _ = tokio::fs::remove_file(&incoming).await;
        return Err(ApplyError::Invalid { message: err.to_string() });
    }

    // ③ fetch 进临时 ref——超时按这次请求实际传输的字节数算，不是固定值（见
    // `bundle_fetch_timeout` 的文档注释）。
    let fetch_timeout = super::bundle_fetch_timeout(body_length);
    let fetch_spec = format!("HEAD:{TMP_REF}");
    if let Err(err) = super::run_git_in(repo_dir, &["fetch", &incoming.display().to_string(), &fetch_spec], fetch_timeout).await {
        let _ = tokio::fs::remove_file(&incoming).await;
        let _ = super::run_git_in(repo_dir, &["update-ref", "-d", TMP_REF], super::GIT_META_TIMEOUT).await;
        return Err(ApplyError::Invalid { message: err.to_string() });
    }

    // ④ 读 tip，写真正被信任的指针——这一步失败归 Io（不是 client 的问题，fetch 都成功了）。
    let tip = super::run_git_in(repo_dir, &["rev-parse", TMP_REF], super::GIT_META_TIMEOUT).await.map_err(ApplyError::Io)?.trim().to_string();
    let project_ref = format!("refs/forge/{project_id}");
    super::run_git_in(repo_dir, &["update-ref", &project_ref, &tip], super::GIT_META_TIMEOUT).await.map_err(ApplyError::Io)?;

    // ④b per-workspace 槽位 ref（见模块头「多槽恢复」）——**best-effort**：legacy 的 project 级
    // ref 上面已经写成功了，本次同步的正确性不受影响，这个槽位只是让**该 workspace 自己的**
    // 增量基线被登记/保活（不被别的 workspace 覆盖、不被 gc 收走）。所以这里失败只 warn 不
    // 向上返回错误——为一条"锦上添花"的登记让整次同步失败、逼 client 重推，代价不对等。
    if let Some(tag) = workspace_tag.and_then(safe_ref_component) {
        let slot_ref = format!("refs/forge/ws/{project_id}/{tag}");
        if let Err(err) = super::run_git_in(repo_dir, &["update-ref", &slot_ref, &tip], super::GIT_META_TIMEOUT).await {
            tracing::warn!(error = %err, slot_ref, "写入 workspace 槽位 ref 失败（best-effort，project 级 ref 已生效）");
        }
    } else if workspace_tag.is_some() {
        // 有 tag 但不安全：宁可退化成单槽，也不把未复检的客户端输入拼进 ref 名（见 safe_ref_component）。
        tracing::warn!(workspace_tag, "workspace_tag 不是 ref 安全组件，跳过槽位 ref（退化为单槽行为）");
    } else {
        // 与上面那条 warn 区分开：这里是"根本没带 tag"（HTTP 旧路径、或客户端未上报），不是"带了但
        // 不安全"。用 debug 而非 warn，依据是一条流量观测：**2026-10-08 runner-pool-2 的 runner docker
        // 日志**里，当天本机与外部机器共 3 次 GitBundle **全部**经 iroh `router.accept`
        // （`operation=GitBundle` 记录都带 workspace_tag）⇒ 这条 HTTP 分支**当前无已知生产流量**
        // （来源：2026-10-08 会话观测，**引用前重查**）。所以它不需要 warn 级可见性。
        //
        // ⚠️ 反过来说：**万一 HTTP 上真出现 git-bundle 流量**（capability 拿不到、走了兜底），
        // `RequestIdentity` 就没有 workspace 维度，槽位 ref 会退化成单槽——而这条 debug 在
        // `RUST_LOG` 未放行 debug 时**完全不可见**。届时这里要升成 warn，同时评估 HTTP 兜底路径
        // 该不该自己带上 workspace 维度。
        tracing::debug!("workspace_tag 缺失（HTTP 旧路径/未携带），只写 project 级 ref，跳过槽位 ref");
    }

    // ⑤ 清理临时 ref 与临时文件（成功路径的收尾；kill 发生在这之前的自愈交给下一次请求
    // 开头的清场逻辑，不是这里的职责）。
    let _ = super::run_git_in(repo_dir, &["update-ref", "-d", TMP_REF], super::GIT_META_TIMEOUT).await;
    let _ = tokio::fs::remove_file(&incoming).await;

    // ⑥ fetch 写入的 objects/refs 以 runner 身份落地——收口成目标属主（见函数文档）。
    // `git fetch` 只写 bare 仓库的 objects/refs 及顶层元数据，绝不写 `worktrees/` 子树
    // （由 `worktree.rs` 独立维护），跳过 `worktrees` 避免每次切 commit 都全树遍历已有大工作树；
    // `repo_dir` 自身、objects/refs 与 EPERM 向上传播语义保持不变。
    let repo_dir = repo_dir.to_path_buf();
    let owner = *owner;
    tokio::task::spawn_blocking(move || owner.chown_tree_excluding(&repo_dir, &["worktrees"]))
        .await
        .expect("chown_tree_excluding 任务 panic")
        .map_err(ApplyError::Io)?;

    Ok(ApplyOutcome { tip })
}

/// 把客户端提供的 `workspace_tag` 收成一个可以安全拼进 git ref 路径的组件；不合法返回 `None`。
///
/// **为什么必须在 runner 侧再挡一道**：`workspace_tag` 来自客户端，capability 的 schema 只约束了
/// `minLength: 1`，wire 反序列化时也不会复检——它一路都是"客户端说什么就是什么"，而我们要把它
/// **拼进 ref 名**。挡下每一类值的效果，都是**让该 workspace 退化回单槽**（上层 best-effort warn、
/// 不报错），**不是"防住了一次攻击"**——这里没有攻击面，只有"畸形输入会连累正常运行"：
/// - `/` 是**主理由**（reviewer 实测）：放行 `a/b` 会在 `refs/forge/ws/{prj}/` 下建出 `a/` 这一层
///   目录；此后**合法**的单组件 tag `a` 想写 `refs/forge/ws/{prj}/a` 就会撞 D/F 冲突、被 git
///   **永久**拒绝且**不可自愈**（那层目录会一直留在那）。放行一个畸形 tag 会连累其它正常 tag。
/// - `..`、空格、控制字符等：git 自己的 ref 名校验（`check-ref-format`）就会拒绝，拼进去的结果是
///   `update-ref` 报错 → 退化单槽。这里提前挡掉，是为了**不依赖 git 报错**来保正确性。
/// - 前导 `-`：挡的是"它在别的调用形态下可能被当 flag 解析"这一风险。注意**在当前代码里它并不
///   构成攻击面**——ref 串恒以 `refs/forge/ws/` 开头，永远不会被 git 当参数 flag 读；这条是加厚，
///   不是补漏洞。
/// - 超长（> `MAX_REF_COMPONENT_LEN`）：挡的是把一条超长 ref 整条打进 warn 日志（噪声、难读）。
///
/// 所以只放行非空、不以 `-` 开头、长度受限、且逐字节落在 `[A-Za-z0-9_-]` 的值；其余一律不写槽位
/// ref（上层退化成 legacy 单槽行为并 warn），**不报错**——一个畸形 tag 不该让正常的同步失败。
/// 返回值借用入参，不额外分配。
fn safe_ref_component(tag: &str) -> Option<&str> {
    if tag.is_empty() || tag.len() > MAX_REF_COMPONENT_LEN || tag.starts_with('-') {
        return None;
    }
    if tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        Some(tag)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn make_source_repo_with_commit(dir: &Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        super::super::run_git_in(dir, &["init", "-q"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(dir, &["config", "user.email", "test@example.com"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(dir, &["config", "user.name", "test"], super::super::GIT_META_TIMEOUT).await.unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        super::super::run_git_in(dir, &["add", "a.txt"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(dir, &["commit", "-q", "-m", "init"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(dir, &["rev-parse", "HEAD"], super::super::GIT_META_TIMEOUT).await.unwrap().trim().to_string()
    }

    /// `safe_ref_component` 的边界集直接单测——把这个守卫钉死。没有它的话，把长度上限整条删掉
    /// 测试也照样全绿（reviewer 实测过），守卫等于无人看守。
    #[test]
    fn safe_ref_component_accepts_only_wellformed_short_ascii_components() {
        // 应拒绝：空、纯点、含 `/`、含空格、前导 `-`（含单个 `-`）、git 有特殊含义的形态
        // （`a..b` 连续点、`a.lock` 保留后缀、`@`）、非 ASCII（`é` 是 2 字节，逐字节校验会拒）、超长。
        for bad in ["", "..", ".", "a b", "-x", "-", "a/b", "a..b", "a.lock", "@", "wé"] {
            assert!(safe_ref_component(bad).is_none(), "{bad:?} 应该被拒绝");
        }
        // 长度上限的边界：恰好 64 放行，多一个字符就拒（含 reviewer 点名的 69 字符）。
        let len64 = "a".repeat(MAX_REF_COMPONENT_LEN);
        let len65 = "a".repeat(MAX_REF_COMPONENT_LEN + 1);
        let len69 = "a".repeat(69);
        assert_eq!(safe_ref_component(&len64), Some(len64.as_str()), "恰好 {MAX_REF_COMPONENT_LEN} 字符应该放行");
        assert!(safe_ref_component(&len65).is_none(), "超过上限一个字符就应该拒绝");
        assert!(safe_ref_component(&len69).is_none(), "69 字符（reviewer 点名）应该拒绝");

        // 应放行：生产形态（`wst_` + 12 位哈希）与常见合法变体。
        for good in ["wst_ab12cd34ef56", "tag-1_ok"] {
            assert_eq!(safe_ref_component(good), Some(good), "{good:?} 应该被放行");
        }
    }

    #[tokio::test]
    async fn apply_bundle_updates_refs_forge_project_id_to_the_bundle_tip() {
        let src = std::env::temp_dir().join(format!("forge-runner-test-bundle-src-{}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-bundle-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);

        let head = make_source_repo_with_commit(&src).await;
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-bundle-{}.bundle", std::process::id()));
        super::super::run_git_in(&src, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        super::super::run_git(&["init", "--bare", &bare.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();

        let outcome = apply_bundle(&bare, bundle_bytes.len() as u64, &bundle_bytes[..], "prj_test0000000000", None, &crate::ownership::WorkspaceOwner::default()).await.expect("apply_bundle 应该成功");
        assert_eq!(outcome.tip, head, "响应的 tip 应该是 bundle 打包时的 HEAD");

        // 【强核验】直接读 bare 仓库磁盘上的 ref，不信响应体。
        let refs = super::super::refs::list_refs(&bare, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        assert_eq!(refs.get("refs/forge/prj_test0000000000"), Some(&head), "refs/forge/{{project_id}} 应该真的落盘指向 tip");
        assert!(!refs.contains_key("refs/bundle-tmp/tip"), "临时 ref 应该在成功路径末尾被清理掉");
        assert!(!bare.join(".bundle-incoming").exists(), "临时文件应该被清理掉");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_file(&bundle_path);
    }

    /// 回归 2026-10-08 事故（runner-pool-2 双向各烧约 5GiB 全量）：带 workspace_tag 时，除了
    /// legacy 的 project 级 ref，还要给**这个 workspace 自己**登记一个槽位 ref。两个 workspace
    /// 各自推来的 tip 因此不会互相覆盖，下次协商的基线才不会被 gc 收走。
    #[tokio::test]
    async fn apply_bundle_with_workspace_tag_writes_both_the_project_ref_and_a_per_workspace_slot() {
        let src = std::env::temp_dir().join(format!("forge-runner-test-bundle-slot-src-{}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-bundle-slot-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);

        let head = make_source_repo_with_commit(&src).await;
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-bundle-slot-{}.bundle", std::process::id()));
        super::super::run_git_in(&src, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        super::super::run_git(&["init", "--bare", &bare.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();

        let outcome = apply_bundle(&bare, bundle_bytes.len() as u64, &bundle_bytes[..], "prj_test0000000000", Some("wst_slot00000001"), &crate::ownership::WorkspaceOwner::default())
            .await
            .expect("apply_bundle 应该成功");
        assert_eq!(outcome.tip, head, "响应的 tip 应该是 bundle 打包时的 HEAD");

        // 【强核验】直接读 bare 仓库磁盘上的 ref，不信响应体——legacy 与槽位两条都要在。
        let refs = super::super::refs::list_refs(&bare, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        assert_eq!(refs.get("refs/forge/prj_test0000000000"), Some(&head), "legacy project 级 ref 必须保持原样写入");
        assert_eq!(refs.get("refs/forge/ws/prj_test0000000000/wst_slot00000001"), Some(&head), "per-workspace 槽位 ref 应该真的落盘指向 tip");
        assert!(!refs.contains_key("refs/bundle-tmp/tip"), "临时 ref 应该在成功路径末尾被清理掉");
        assert!(!bare.join(".bundle-incoming").exists(), "临时文件应该被清理掉");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_file(&bundle_path);
    }

    /// 直接照着 2026-10-08 事故的通过/失败判据：**两个 workspace 各推一条不同 tip，互不覆盖**。
    /// 修复前只有 `refs/forge/{project_id}` 一个槽，第二次推送就把第一次的 tip 覆盖成孤儿（随后
    /// 被 gc 收走），下一个客户端再来协商就找不到基线、只能推全量自包含 bundle——这正是
    /// runner-pool-2 双向各烧约 5GiB 的形态。修复后两个槽位各留各的；legacy project 级 ref 仍是
    /// "最后推送者覆盖"，这是刻意保留的迁移前语义。
    #[tokio::test]
    async fn apply_bundle_keeps_one_slot_per_workspace_so_a_second_workspace_does_not_evict_the_first() {
        let src = std::env::temp_dir().join(format!("forge-runner-test-bundle-multi-src-{}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-bundle-multi-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);

        // —— workspace A：第一个 commit，打成 bundle A。
        let tip_a = make_source_repo_with_commit(&src).await;
        let bundle_a = std::env::temp_dir().join(format!("forge-runner-test-bundle-multi-a-{}.bundle", std::process::id()));
        super::super::run_git_in(&src, &["bundle", "create", &bundle_a.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT).await.unwrap();
        let bytes_a = std::fs::read(&bundle_a).unwrap();

        super::super::run_git(&["init", "--bare", &bare.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();

        apply_bundle(&bare, bytes_a.len() as u64, &bytes_a[..], "prj_test0000000000", Some("wst_aaaa00000001"), &crate::ownership::WorkspaceOwner::default())
            .await
            .expect("workspace A 的 bundle 应该成功");
        // 中间检查：A 自己先落对了，后面 B 覆盖不上才算真证明（否则可能整条链路都没写）。
        let refs = super::super::refs::list_refs(&bare, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        assert_eq!(refs.get("refs/forge/ws/prj_test0000000000/wst_aaaa00000001"), Some(&tip_a), "推送 A 之后 A 的槽位应指向 tip_a");

        // —— workspace B：在同一仓库上再做一次提交，打成自包含 bundle B。
        std::fs::write(src.join("b.txt"), b"second").unwrap();
        super::super::run_git_in(&src, &["add", "b.txt"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&src, &["commit", "-q", "-m", "second"], super::super::GIT_META_TIMEOUT).await.unwrap();
        let tip_b = super::super::run_git_in(&src, &["rev-parse", "HEAD"], super::super::GIT_META_TIMEOUT).await.unwrap().trim().to_string();
        assert_ne!(tip_a, tip_b, "两次推送的 tip 必须不同，否则这条测试证明不了任何事");
        let bundle_b = std::env::temp_dir().join(format!("forge-runner-test-bundle-multi-b-{}.bundle", std::process::id()));
        super::super::run_git_in(&src, &["bundle", "create", &bundle_b.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT).await.unwrap();
        let bytes_b = std::fs::read(&bundle_b).unwrap();

        apply_bundle(&bare, bytes_b.len() as u64, &bytes_b[..], "prj_test0000000000", Some("wst_bbbb00000002"), &crate::ownership::WorkspaceOwner::default())
            .await
            .expect("workspace B 的 bundle 应该成功");

        // 【核心断言——事故的通过判据】A 的槽位没有被 B 的推送覆盖；B 的槽位指向自己的 tip。
        let refs = super::super::refs::list_refs(&bare, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        assert_eq!(refs.get("refs/forge/ws/prj_test0000000000/wst_aaaa00000001"), Some(&tip_a), "workspace A 的槽位必须仍是 tip_a，不能被 B 覆盖（这正是修复前的失败点）");
        assert_eq!(refs.get("refs/forge/ws/prj_test0000000000/wst_bbbb00000002"), Some(&tip_b), "workspace B 的槽位应指向 tip_b");
        assert_eq!(refs.get("refs/forge/prj_test0000000000"), Some(&tip_b), "legacy project 级 ref 保持迁移前语义：最后推送者覆盖");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_file(&bundle_a);
        let _ = std::fs::remove_file(&bundle_b);
    }

    /// `workspace_tag` 是客户端给的，capability schema 只有 `minLength: 1`、wire 反序列化不复检，
    /// 而它要被拼进 git ref 路径——所以 runner 侧必须本地复检。这条测试钉住两件事：畸形 tag
    /// **不会**让同步失败（best-effort），且**一个槽位 ref 都不会落盘**（不把客户端输入当命令参数）。
    #[tokio::test]
    async fn apply_bundle_skips_the_slot_for_ref_unsafe_workspace_tags() {
        let src = std::env::temp_dir().join(format!("forge-runner-test-bundle-unsafe-src-{}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-bundle-unsafe-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);

        let head = make_source_repo_with_commit(&src).await;
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-bundle-unsafe-{}.bundle", std::process::id()));
        super::super::run_git_in(&src, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        super::super::run_git(&["init", "--bare", &bare.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();

        // 五类越界值各验一次：内嵌 `/`（会建出目录层、永久堵住合法单组件 tag，最该挡的一条）、
        // `..`、空格、前导 `-`（加厚，非攻击面）、空串（唯一走上面 else-if warn 分支的输入）。
        for tag in ["../evil", "a b", "-x", "a/b", ""] {
            let outcome = apply_bundle(&bare, bundle_bytes.len() as u64, &bundle_bytes[..], "prj_test0000000000", Some(tag), &crate::ownership::WorkspaceOwner::default())
                .await
                .unwrap_or_else(|e| panic!("畸形 tag {tag:?} 不该让同步失败：{e:?}"));
            assert_eq!(outcome.tip, head, "畸形 tag {tag:?} 仍应正常应用 bundle");
        }

        let refs = super::super::refs::list_refs(&bare, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        assert_eq!(refs.get("refs/forge/prj_test0000000000"), Some(&head), "legacy project 级 ref 不受畸形 tag 影响");
        assert!(!refs.keys().any(|k| k.starts_with("refs/forge/ws/")), "畸形 tag 一个槽位 ref 都不该落盘，实际 refs: {refs:?}");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_file(&bundle_path);
    }

    #[tokio::test]
    async fn apply_bundle_rejects_corrupted_bundle_as_invalid() {
        let bare = std::env::temp_dir().join(format!("forge-runner-test-bundle-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bare);
        super::super::run_git(&["init", "--bare", &bare.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();

        let garbage = b"this is not a git bundle at all";
        let result = apply_bundle(&bare, garbage.len() as u64, &garbage[..], "prj_test0000000000", None, &crate::ownership::WorkspaceOwner::default()).await;
        assert!(matches!(result, Err(ApplyError::Invalid { .. })), "损坏的 bundle 应该被判定 Invalid: {result:?}");

        // 【硬核验】拒绝之后不应该有任何 ref 被创建，也不应该留下临时文件——闭环清理。
        let refs = super::super::refs::list_refs(&bare, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        assert!(refs.is_empty());
        assert!(!bare.join(".bundle-incoming").exists());

        let _ = std::fs::remove_dir_all(&bare);
    }

    #[tokio::test]
    async fn apply_bundle_self_heals_leftover_state_from_a_previous_interrupted_attempt() {
        // 模拟"上一次请求在步骤⑤清理之前被 kill"——手工在 bare 仓库里留下残留的临时文件
        // 和临时 ref，确认这一次请求开始时会先清场，不会被残留状态干扰。
        let src = std::env::temp_dir().join(format!("forge-runner-test-bundle-heal-src-{}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-bundle-heal-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);

        let head = make_source_repo_with_commit(&src).await;
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-bundle-heal-{}.bundle", std::process::id()));
        super::super::run_git_in(&src, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        super::super::run_git(&["init", "--bare", &bare.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();
        // 手工留下"上一次中断"的残留：一个假的临时 ref + 一份垃圾临时文件。临时 ref 要指向
        // 一个 bare 仓库里**真实存在**的对象（`update-ref` 会拒绝指向不存在对象的 ref，这
        // 本身也印证了"孤儿垃圾不会污染仓库健康度"那条推理）——先把 push 一次这个 commit
        // 进 bare（不经过 bundle 机制，单纯是为了让对象在场），再手工把临时 ref 指过去，
        // 模拟"上一次 fetch 已经完成、对象已经写入，但 update-ref 到真正指针之前被杀"。
        super::super::run_git_in(&src, &["push", &bare.display().to_string(), "HEAD:refs/forge/_seed_only_delete_me"], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();
        super::super::run_git_in(&bare, &["update-ref", TMP_REF, &head], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&bare, &["update-ref", "-d", "refs/forge/_seed_only_delete_me"], super::super::GIT_META_TIMEOUT).await.unwrap();
        std::fs::write(bare.join(".bundle-incoming"), b"leftover garbage from a killed attempt").unwrap();

        let outcome = apply_bundle(&bare, bundle_bytes.len() as u64, &bundle_bytes[..], "prj_test0000000000", None, &crate::ownership::WorkspaceOwner::default()).await.expect("应该能正常应用，不被残留状态卡住");
        assert_eq!(outcome.tip, head);

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_file(&bundle_path);
    }

    /// 回归单测：`apply_bundle` 对新落盘的对象与 refs（含 `refs/forge/ws/...`）执行属主收口，
    /// 但绝不遍历或修改 bare 仓库下 `worktrees/` 子树（由 `worktree.rs` 独立维护）。
    #[tokio::test]
    async fn apply_bundle_chowns_objects_and_refs_without_descending_into_worktrees() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let src = std::env::temp_dir().join(format!("forge-runner-test-bundle-own-src-{}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-bundle-own-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);

        let head = make_source_repo_with_commit(&src).await;
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-bundle-own-{}.bundle", std::process::id()));
        super::super::run_git_in(&src, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        super::super::run_git(&["init", "--bare", &bare.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();

        // 在 bare 仓库下预置 `worktrees/ws_existing/secret/sentinel.txt` 模拟已有工作树元数据。
        let wt_secret_dir = bare.join("worktrees/ws_existing/secret");
        let wt_sentinel = wt_secret_dir.join("sentinel.txt");
        std::fs::create_dir_all(&wt_secret_dir).unwrap();
        std::fs::write(&wt_sentinel, b"keep-untouched").unwrap();

        let (euid, egid) = crate::ownership::current_identity();
        if euid == 0 {
            let target_uid = euid.wrapping_add(1);
            let owner = crate::ownership::WorkspaceOwner::from_config(Some(target_uid), None);
            let outcome = apply_bundle(
                &bare,
                bundle_bytes.len() as u64,
                &bundle_bytes[..],
                "prj_test0000000000",
                Some("wst_own000000001"),
                &owner,
            )
            .await
            .expect("root 下 apply_bundle 应成功");
            assert_eq!(outcome.tip, head);

            assert_eq!(std::fs::symlink_metadata(&bare).unwrap().uid(), target_uid);
            assert_eq!(
                std::fs::symlink_metadata(bare.join("refs/forge/prj_test0000000000")).unwrap().uid(),
                target_uid
            );
            assert_eq!(
                std::fs::symlink_metadata(bare.join("refs/forge/ws/prj_test0000000000/wst_own000000001"))
                    .unwrap()
                    .uid(),
                target_uid
            );
            assert_eq!(
                std::fs::symlink_metadata(&wt_sentinel).unwrap().uid(),
                0,
                "worktrees/ 下的文件属主绝不能被 apply_bundle 修改"
            );
        } else {
            // 非 root：把 worktrees/ws_existing/secret 设成 0o000，若 apply_bundle 退回全树 chown_tree 会直接炸 PermissionDenied。
            std::fs::set_permissions(&wt_secret_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let owner = crate::ownership::WorkspaceOwner::from_config(Some(euid), Some(egid));
            let res = apply_bundle(
                &bare,
                bundle_bytes.len() as u64,
                &bundle_bytes[..],
                "prj_test0000000000",
                Some("wst_own000000001"),
                &owner,
            )
            .await;
            std::fs::set_permissions(&wt_secret_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            let outcome = res.expect("apply_bundle 跳过 worktrees/ 后不得被其下不可读目录阻断");
            assert_eq!(outcome.tip, head);
            let slot_ref_path = bare.join("refs/forge/ws/prj_test0000000000/wst_own000000001");
            assert!(slot_ref_path.exists(), "槽位 ref 必须成功落盘");
            assert_eq!(std::fs::symlink_metadata(&slot_ref_path).unwrap().uid(), euid);
        }

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_file(&bundle_path);
    }
}
