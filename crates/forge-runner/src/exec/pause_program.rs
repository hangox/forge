//! `forge-pause` 的安装与启动自检（`docs/design/32` §4.2 交付 + §七 D2）。
//!
//! # 这个模块要解决的问题
//!
//! 计划执行路径的容器需要一个常驻 PID1（`forge-pause`），它以**只读挂载**的方式进容器：
//! `-v <宿主绝对路径>:/forge-pause:ro`。
//!
//! 🔴 **源路径由宿主 daemon 的文件系统解析，不是由运行器容器的文件系统解析。** 32 号 §4.3.1 ⑧
//! 实测：拿一个"只在运行器容器里存在"的路径当源，`docker run` **不报错**，容器里那个路径
//! 变成一个**空目录**。⇒ 二进制必须放在**同路径挂载可见**的目录里（本模块选
//! `<workspace_root>/.forge-bin/`——是 `workspace_root` 本身，不是它的父目录；
//! 2026-09-14 三台 docker runner 实测证实 `workspace_root` 就是被
//! `docker run -v {workspace_root}:{workspace_root}` 同路径挂载的那一层，见 `install()`
//! 的注释），而且**做错了不会有任何东西报错**——所以要自检。
//!
//! # D2 自检的关键设计：自检镜像里**故意不放** pause
//!
//! 自检必须能验到"bind 路径对不对"。如果自检用的镜像自己就含 `/forge-pause`，那么**路径写错
//! 也照样能跑起来**，自检就变成了一个永远绿的装饰。
//! ⇒ 自检镜像是一个**空壳**（`POST /images/create?fromSrc=-` 现场 import 的、只含一个标记文件
//! 的极小镜像），`/forge-pause` **只能**来自那个 bind 挂载。于是：
//!
//! | 故障 | 自检观察到 |
//! |---|---|
//! | 宿主路径不对（daemon 把它当"要新建的目录"） | 容器起不来（无法 exec） |
//! | 二进制不是静态链接（目标镜像缺动态库） | 同上——注意自检镜像里**什么动态库都没有**，所以这一条也被它覆盖 |
//! | entrypoint 写错 | 同上 |
//!
//! 用 import 而不是"随便找一个已有的镜像"：全新机器上可能**一个镜像都没有**，而 runner 启动时
//! 又不该假定能访问 registry。import 不需要任何外部依赖。

use std::path::{Path, PathBuf};

use super::docker_api::{CreateContainerRequest, DockerApi, HostConfig};

/// 容器内的固定路径。它就是 `PlanContainer.entrypoint` 里的那一项。
pub const CONTAINER_PATH: &str = "/forge-pause";

/// 宿主可见目录名：`<workspace_root>/.forge-bin/`（32 号 §4.2 原文写的是父目录，
/// 2026-09-14 已按生产实测修正，见 `install()` 的注释）。
const FORGE_BIN_DIR: &str = ".forge-bin";

/// 环境变量覆盖：部署方可以把二进制放在任意位置，只要 daemon 能看见。
pub const PAUSE_BIN_ENV: &str = "FORGE_PAUSE_BIN";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseProgram {
    /// 宿主上的绝对路径——**必须**是 daemon 解析得到的那个路径（见模块头）。
    pub host_path: PathBuf,
    /// 容器内的路径，恒为 [`CONTAINER_PATH`]。
    pub container_path: String,
    /// 这个二进制是否来自显式指定（`FORGE_PAUSE_BIN`）而不是"runner 可执行文件同级"。
    /// 只用于日志：排查"用的是哪一份"时，这个信息省一次猜测。
    pub from_env: bool,
}

impl PauseProgram {
    /// 生成只读挂载参数：`<宿主路径>:/forge-pause:ro`。
    pub fn bind_arg(&self) -> String {
        format!("{}:{}:ro", self.host_path.display(), self.container_path)
    }
}

/// 找到 pause 二进制。顺序：显式路径 → `FORGE_PAUSE_BIN` → **runner 可执行文件同级**。
///
/// "同级"是刻意的默认：部署把两个产物放一起，就不需要额外配置；而要在别处放（不同挂载布局）
/// 时用环境变量覆盖。
pub fn locate(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return if p.is_file() {
            Ok(p.to_path_buf())
        } else {
            Err(format!(
                "显式指定的 forge-pause 不存在或不是文件：{}",
                p.display()
            ))
        };
    }
    if let Ok(raw) = std::env::var(PAUSE_BIN_ENV) {
        let p = PathBuf::from(&raw);
        return if p.is_file() {
            Ok(p)
        } else {
            Err(format!("{PAUSE_BIN_ENV}={raw} 指向的不是一个文件"))
        };
    }
    let exe = std::env::current_exe().map_err(|e| format!("取 runner 可执行文件路径失败: {e}"))?;
    let sibling = exe.with_file_name("forge-pause");
    if sibling.is_file() {
        return Ok(sibling);
    }
    Err(format!(
        "找不到 forge-pause：既没有 {PAUSE_BIN_ENV}，{} 也不存在。\
         计划执行需要它作为容器 PID1；单发路径不需要，所以这不是致命错误——但它意味着本机不能宣称 job.execution-plan.v1。",
        sibling.display()
    ))
}

/// 把 pause 安装到 daemon 可见的位置，返回挂载要用的路径。
///
/// 🔴 **2026-09-14 修正**：本函数原先用的是 `workspace_root.parent()`，这个假设与生产实际
/// 不符——已在 runner-pool-1/runner-linux-1/runner-linux-3 三台实测证实 `runner.toml` 的
/// `workspace_root` 本身就是同路径挂载的共享根（`ownership.rs:26-27`：
/// `docker run -v {workspace_root}:{workspace_root}`），下面挂着 `ws/`（各 job 的
/// workspace）、`logs/`、`repos/` 等一堆兄弟目录；不是某个 job 自己的目录、其父目录也不在
/// DooD 挂载范围内（生产上 `/srv` 属主是 root，容器内 `create_dir_all` 会
/// `Permission denied`）。用 `workspace_root` 本身（不取父目录）才对：
/// `.forge-bin` 跟 `ws/`、`logs/` 一样是 workspace_root 的兄弟目录，不属于任何一个 job 的
/// workspace，原先"不跟着 job 一起被清理/换属主"这条设计意图保持不变，只是挂载点算错了一层。
pub fn install(workspace_root: &Path, source: &Path) -> Result<PauseProgram, String> {
    let dir = workspace_root.join(FORGE_BIN_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    let target = dir.join("forge-pause");

    // 幂等：内容一致就不重复写（避免每次启动都动一个正在被别的容器挂着的文件）。
    let same = match (std::fs::read(source), std::fs::read(&target)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        // 先写临时文件再 rename：直接覆盖一个可能正在被挂载的文件，会得到"写了一半被读到"
        // 这种无法复现的故障。rename 在同目录内是原子的。
        let tmp = dir.join(format!(".forge-pause.tmp.{}", std::process::id()));
        std::fs::copy(source, &tmp)
            .map_err(|e| format!("复制 {} → {} 失败: {e}", source.display(), tmp.display()))?;
        set_executable(&tmp)?;
        std::fs::rename(&tmp, &target)
            .map_err(|e| format!("重命名 {} → {} 失败: {e}", tmp.display(), target.display()))?;
    }
    set_executable(&target)?;

    Ok(PauseProgram {
        host_path: target,
        container_path: CONTAINER_PATH.to_string(),
        from_env: std::env::var(PAUSE_BIN_ENV).is_ok(),
    })
}

/// 判断"是否还需要补可执行位"——**只看 mode，属主不在它的作用域里**。
///
/// 🔴 这一步是刻意的**结构性隔离**，不是"恰好忘了写属主条件"：属主不是我们时 `chmod` 会
/// EPERM，而"mode 本来就对"恰恰是最需要短路的那一格。2026-09-14 在 runner-linux-1 上实测到的
/// D2 自检失败就是它：
/// `给 /srv/forge/.forge-bin/forge-pause 加可执行位失败: Operation not permitted (os error 1)`
/// ——文件由 root 上传（**属主 root、mode 已经 0755**），旧实现无条件 `chmod` ⇒ EPERM。
/// ⇒ 生产上属主**正是**不匹配的那个方向，所以"属主匹配才短路"等于这一格永不短路、原样复发。
///
/// 把它抽成一个只接收 `mode` 的**纯函数**，是为了让"短路不考虑属主"**在签名层面成立**：
/// 想加属主条件就必须先改签名、把 owner 传进来，那是一个显式且 review 看得见的动作。
/// 同时它让这个判断**不依赖运行身份就能单测**——原来那条用 `/bin/ls` 复现生产现场的测试
/// 在 CI 里（`rust-test` 无 `user:` ⇒ 跑在 root 下，而 `/bin/ls` 属主也是 root）会**自我
/// 跳过**，光靠它守不住这个决策（见那条测试注释与 `needs_chmod_*` 的对照）。
///
/// 判据是"**所有身份**都可执行"（user+group+other 三个 x 位齐）：容器里跑 job 的 uid 与
/// runner 未必相同，所以只要求"属主可执行"不够；反过来多收权限也没收益，白白多一次可能
/// EPERM 的 syscall。
fn needs_chmod(mode: u32) -> bool {
    mode & 0o111 != 0o111
}

/// 确保 pause 二进制**对所有身份都可执行**。
///
/// 🔴 **幂等短路**（与 `ownership.rs::chown_path` 同一惯用法：已经对了就"一个多余的 syscall
/// 都不发"）。要不要补**只由 `needs_chmod` 决定**，而它只看 mode——见它的注释，那里写了
/// 为什么属主**不能**进这个条件。
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("读 {} 的元数据失败: {e}", path.display()))?;
    let mode = meta.permissions().mode();

    if !needs_chmod(mode) {
        return Ok(());
    }

    // 到这里说明确实缺可执行位，只能改 mode——而 chmod 只有属主（或 root）做得了。
    // 属主不是我们时把**原因**写进错误里：否则现场只有一句 "Operation not permitted"，
    // 得靠反推文件属主才想得到（2026-09-14 那次就是这样排查的）。
    let mut perm = meta.permissions();
    perm.set_mode(0o755);
    std::fs::set_permissions(path, perm).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            let (euid, _) = crate::ownership::current_identity();
            format!(
                "给 {} 加可执行位失败: {e}（该文件属主 uid={}，当前进程 euid={euid}——\
                 chmod 只有属主或 root 做得了。修法：把该文件属主改成 runner 账号，\
                 或由部署方在放置它时就带上可执行位，两者都不需要 runner 自己 chmod）",
                path.display(),
                meta.uid()
            )
        } else {
            format!("给 {} 加可执行位失败: {e}", path.display())
        }
    })
}

/// 自检用镜像的引用。
fn check_image_ref() -> String {
    format!("forge-pause-selfcheck:{}", std::process::id())
}

/// 造一个"空壳"镜像的 rootfs tar：只含一个标记文件。
///
/// 刻意**不含** `forge-pause`——原因见模块头（自检必须能验到 bind 路径）。
fn rootfs_tar() -> Result<Vec<u8>, String> {
    let mut builder = tar::Builder::new(Vec::new());
    let body = b"forge-pause self-check image; /forge-pause comes from the bind mount only\n";
    let mut header = tar::Header::new_gnu();
    header
        .set_path("forge-pause-selfcheck-marker")
        .map_err(|e| format!("tar 头设置失败: {e}"))?;
    header.set_size(body.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append(&header, &body[..])
        .map_err(|e| format!("tar 追加失败: {e}"))?;
    builder
        .into_inner()
        .map_err(|e| format!("tar 收尾失败: {e}"))
}

/// D2 启动自检的一条龙入口：locate → install → self_check（32 号 §七）。
///
/// `Ok` 表示"这台 runner 现在真的能跑计划 job"，调用方据此宣称 `job.execution-plan.v1`；
/// `Err(reason)` **不是**致命错误——单发路径完全不依赖 pause，照常可用。调用方要做的是
/// **不宣称**那个能力（manager 的能力门禁于是根本不会派计划 job 过来），并把 `reason` 写进日志。
///
/// 为什么组装放在这里而不是让 main.rs 自己拼三步：三步之间的顺序与参数是有讲究的
/// （self_check 必须用 install 之后的宿主路径；locate 允许显式/环境变量/同级三种来源），
/// 而且**计划路径每次执行时也要走同一套 locate+install**（见 `exec/mod.rs::execute_plan`）
/// ——两份拼法迟早会分叉。这里只多加了 self_check 与 DockerApi 的构造。
pub async fn prepare_for_execution_plan(workspace_root: &Path) -> Result<PauseProgram, String> {
    let source = locate(None)?;
    let program = install(workspace_root, &source)?;
    let api = DockerApi::new(super::docker_api::default_socket_path());
    self_check(&api, &program).await?;
    Ok(program)
}

/// D2 启动自检：**真起一个容器**，确认 daemon 真的能用这个路径把 pause 作为 PID1 拉起来。
///
/// 失败就是失败，不要降级成 warn——它的全部价值在于把"第一次派计划型 job 时才炸"提前到
/// "启动时就响"。调用方据此决定**不宣称** `job.execution-plan.v1`。
pub async fn self_check(api: &DockerApi, program: &PauseProgram) -> Result<(), String> {
    let image = check_image_ref();
    let container = format!("forge-pause-selfcheck-{}", std::process::id());

    // 前置：宿主路径必须真是一个文件、且可执行。这一步比容器便宜，先做。
    if !program.host_path.is_file() {
        return Err(format!(
            "宿主上 {} 不是文件（bind 源会被 daemon 当成'要新建的目录'，容器里就是个空目录）",
            program.host_path.display()
        ));
    }

    api.import_image(
        "forge-pause-selfcheck",
        &std::process::id().to_string(),
        rootfs_tar()?,
    )
    .await
    .map_err(|e| format!("import 自检镜像失败: {e}"))?;

    // 无论成功失败都要收尾：留下一个 -selfcheck 容器/镜像，就是"自检把自己变成了残留物"。
    let result = async {
        let _ = api.remove_container(&container, true, true).await;
        let req = CreateContainerRequest {
            image: image.clone(),
            cmd: Vec::new(),
            entrypoint: Some(vec![CONTAINER_PATH.to_string()]),
            env: Vec::new(),
            working_dir: None,
            user: None,
            labels: [("forge.pause.selfcheck".to_string(), "1".to_string())].into_iter().collect(),
            host_config: HostConfig { binds: vec![program.bind_arg()], ..Default::default() },
        };
        api.create_container(&container, &req).await.map_err(|e| format!("创建自检容器失败: {e}"))?;
        api.start_container(&container).await.map_err(|e| format!("启动自检容器失败: {e}"))?;

        // 🔴 必须问"它还在跑吗"。`start` 返回 200 **不代表**里面的程序起来了：
        // bind 源是个空目录时，容器会以 "exec /forge-pause: ..." 立刻退出，而 start 依然 200。
        // 只判 start 的返回值，就等于把这条自检写成永远绿的装饰。
        let inspect = api.inspect_container(&container).await.map_err(|e| format!("查询自检容器状态失败: {e}"))?;
        match super::docker_api::container_is_running(&inspect) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let detail = inspect
                    .get("State")
                    .and_then(|s| s.get("Error"))
                    .and_then(|e| e.as_str())
                    .unwrap_or("")
                    .to_string();
                Err(format!(
                    "自检容器启动后立刻退出了 ⇒ daemon 无法用 {} 作为容器 PID1。\
                     最常见的原因：这个路径在**宿主 daemon 的文件系统**上不存在（DooD 下源路径由 daemon 解析，不是由运行器容器解析），\
                     于是 daemon 把它当成'要新建的目录'、容器里变成空目录。state.Error={detail:?}",
                    program.host_path.display()
                ))
            }
            Err(e) => Err(format!("解析自检容器状态失败: {e}")),
        }
    }
    .await;

    let _ = api.remove_container(&container, true, true).await;
    let _ = api.remove_image(&image).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 找不到时要**说清找了哪几个地方**，而不是一句"not found"。
    /// 判据（§㉟ 正向操作化）：报告否定性结论时必须交出搜索范围。
    #[test]
    fn locate_reports_every_place_it_looked() {
        let err = locate(Some(Path::new("/definitely/not/here/forge-pause"))).unwrap_err();
        assert!(
            err.contains("/definitely/not/here/forge-pause"),
            "错误里必须带上被查的路径：{err}"
        );
    }

    #[test]
    fn bind_arg_is_read_only_and_uses_the_fixed_container_path() {
        let p = PauseProgram {
            host_path: PathBuf::from("/srv/forge/.forge-bin/forge-pause"),
            container_path: CONTAINER_PATH.to_string(),
            from_env: false,
        };
        assert_eq!(
            p.bind_arg(),
            "/srv/forge/.forge-bin/forge-pause:/forge-pause:ro"
        );
        assert!(
            p.bind_arg().ends_with(":ro"),
            "必须是只读挂载：容器没有理由写它"
        );
    }

    /// 2026-09-14 修正：`.forge-bin` 是 `workspace_root` 本身的子目录（跟 `ws/`、`logs/`
    /// 平级），不是 `workspace_root` 的父目录下——`workspace_root` 才是被同路径挂载的那一层
    /// （见 `install()` 的修正注释与三台实测）。旧版本此处断言 `workspace_root.parent()`，
    /// 与生产 `runner.toml` 的实际配置（`workspace_root = "/srv/forge"`）不符，
    /// 曾导致 `install()` 在真实 runner 上对着 `/srv/.forge-bin` 写、因权限不足静默不宣称
    /// `job.execution-plan.v1`。
    ///
    /// 🔴 **⚠️ 这条断言没有判别力，不要把它当成回归防线**（2026-09-14 复核指出）：它从头到尾
    /// 没有调用过 `install()`，只测了 `std::path::Path::join` 本身，**任何实现都能通过它**
    /// ——把 `install()` 改回 `workspace_root.parent()` 它照样绿。保留它只是因为"路径拼接的
    /// 直觉没错"这件事本身无害；**真正抓这个回归的是下面那条
    /// `install_places_binary_directly_under_workspace_root_not_its_parent`**（它真的调
    /// `install()`，且不依赖 docker / 真 pause 二进制，所以在 CI 里一定执行得到）。
    #[test]
    fn install_dir_is_workspace_root_itself_joined_with_forge_bin() {
        let workspace_root = Path::new("/srv/forge");
        assert_eq!(
            workspace_root.join(FORGE_BIN_DIR),
            Path::new("/srv/forge/.forge-bin")
        );
    }

    /// 🔴 **这条测试存在的唯一意义**：在**不依赖 docker、也不依赖真 pause 二进制**的前提下，
    /// 真正抓住 `workspace_root` vs `workspace_root.parent()` 这个具体回归。
    ///
    /// 为什么必须是这一条（2026-09-14 复核发现的口子）：断言 `install()` 落点的那三条
    /// `live_tests` 都依赖 `experiments/docker-multistep-spike/build/forge-pause` 这个二进制，
    /// 而 CI 的 `test-rust` job 既不建它、也不设 `FORGE_PAUSE_BIN` ⇒ 那三条在 CI 里
    /// **永远静默 SKIP**（`pause_bin()` 找不到就 `eprintln!("SKIP…")` 然后 `return`，
    /// 跳过路径返回 `Ok`——**和真跑通过在测试汇总里长得一模一样**）。
    /// ⇒ 在那之前，`install()` 被改回旧 bug 时 **CI 照样全绿**，这次修复的回归防线在生产上
    /// 根本不存在。本测试放在 `#[cfg(test)] mod tests`（不是 `live_tests`）、不用任何外部
    /// 文件，所以 CI 一定会真的执行到它。
    ///
    /// ⚠️ **判别力的来源**：`root` 故意是 `base` 的**子目录**而不是 `base` 本身——否则
    /// "workspace_root" 与"workspace_root 的父目录"会算出同一个路径，这条断言就恒成立了
    /// （§107 那类"mutation 其实是等价重写"的坑）。
    #[test]
    fn install_places_binary_directly_under_workspace_root_not_its_parent() {
        let base = std::env::temp_dir().join(format!("forge-pause-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let source = base.join("fake-pause");
        std::fs::create_dir_all(&base).expect("建临时根目录应成功");
        std::fs::write(&source, b"not a real pause binary\n").expect("写假 pause 应成功");

        let root = base.join("srv-forge");
        std::fs::create_dir_all(&root).expect("建临时 workspace_root 应成功");

        let program = install(&root, &source).expect("安装应成功");

        // ① 先证明 `install()` 真的执行了。没有这一条，下面的路径断言可能是"什么都没做"
        //    的假绿（§91/§137：探针失效和真的没问题，输出同形）。
        assert!(
            program.host_path.is_file(),
            "安装后该路径上必须真有一个文件（这条同时证明 install() 真的跑了）：{}",
            program.host_path.display()
        );
        // ② 正向断言：落在 workspace_root **自己**下面——那才是被 DooD 同路径挂载的那一层。
        assert_eq!(
            program.host_path,
            root.join(".forge-bin/forge-pause"),
            "pause 必须装在 workspace_root 自己下面，不是它的父目录下面"
        );
        // ③ 反向对照：父目录下**不该**出现 `.forge-bin`——这正是 2026-09-14 修掉的那个 bug
        //    （生产上 `/srv` 属主是 root，容器内 create_dir_all 会 Permission denied）。
        assert!(
            !base.join(".forge-bin").exists(),
            "workspace_root 的父目录下不该被创建 .forge-bin：{}",
            base.display()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// rootfs tar 必须是一个合法的 tar，且**只有标记文件**——不含 forge-pause。
    /// 后者是自检有没有判别力的前提（模块头那张表），不是实现细节。
    #[test]
    fn rootfs_tar_contains_only_the_marker() {
        let bytes = rootfs_tar().expect("生成 tar 应成功");
        let mut names = Vec::new();
        let mut archive = tar::Archive::new(&bytes[..]);
        for entry in archive.entries().expect("tar 应可读") {
            let entry = entry.expect("条目应可读");
            names.push(
                entry
                    .path()
                    .expect("条目路径应可读")
                    .to_string_lossy()
                    .to_string(),
            );
        }
        assert_eq!(names, vec!["forge-pause-selfcheck-marker".to_string()]);
        assert!(
            !names
                .iter()
                .any(|n| n.contains("forge-pause\"") || n == "forge-pause"),
            "自检镜像里绝不能自带 /forge-pause——否则 bind 路径写错了自检照样绿：{names:?}"
        );
    }

    /// `needs_chmod` 是**纯函数**，判别力不依赖"测试跑在什么身份下"——所以这一条在 CI
    ///（`rust-test` 跑在 root）里**也真的会跑**，不像 `/bin/ls` 那条会自我跳过。
    ///
    /// 它守的正是那个决策本身：**短路条件里不许考虑属主**。属主不在 `needs_chmod` 的签名里
    ///（想加就得先改签名——一个显式、review 看得见的动作），而"只看 mode"这件事在这里被
    /// 正反两个方向钉住。
    #[test]
    fn needs_chmod_judges_by_mode_only() {
        // 三个 x 位齐 ⇒ 不需要补。四种都是"已经全员可执行"的形态，其中 0o711 是刻意挑的：
        // 它三个 x 位齐但**不是 0o755** —— 若实现写成"不等于 0o755 就补"，这一格会红。
        for mode in [0o755, 0o555, 0o777, 0o711] {
            assert!(
                !needs_chmod(mode),
                "{mode:o}：user/group/other 三个 x 位都齐 ⇒ 任何 uid 都 exec 得动，不该再 chmod"
            );
        }
        // 缺任一 x 位 ⇒ 必须补。前三条**逐位**覆盖"只缺 other / 只缺 group / 只缺 user"
        //（0o554 / 0o545 / 0o455）：容器里跑 job 的 uid 未必是属主，缺哪一位都不行。
        for mode in [0o554, 0o545, 0o455, 0o644, 0o600, 0o700] {
            assert!(
                needs_chmod(mode),
                "{mode:o}：缺 x 位 ⇒ 必须补（注意 0o700 只对属主可执行，容器里换一个 uid 就不行）"
            );
        }
    }

    /// 幂等短路的 **syscall 级**证据：mode 已经对了就不该发 `chmod`。
    ///
    /// 探针原理：POSIX 规定 `chmod` 会推进 inode 的 **ctime**（即使新 mode 与旧 mode 相同），
    /// 所以"ctime 没动"是一个可观测的"没有发生 chmod"。本机实测（APFS，纳秒精度）：同 mode 的
    /// chmod 在同一秒内也会让 ctime 前进（同 mode 实测中位约 14.5µs，10 次全部推进）。
    ///
    /// ⚠️ 但**不是所有环境都成立**：有两台 CI runner 上观测到 chmod 不推进 ctime，根因未定位
    /// （同一镜像在本机容器里会推进）⇒ 见下方正对照的 SKIP 分支注释。
    ///
    /// 🔴 **"ctime 没动"单独不构成证据**——"探针看不见 ctime 变化"与"真的没发 syscall"输出
    /// 完全一样（§㊺：探针坏了和被测对象正常同形）。所以同一条测试里带一个**正对照**：
    /// 把 mode 设成确实不对的，确认这个环境下 chmod 真的会让 ctime 动。没有正对照时，这条测试
    /// 在 ctime 精度不足的文件系统上会**静默退化成恒真断言**——那正是它想防的那种事。
    #[test]
    fn set_executable_skips_chmod_when_mode_is_already_executable() {
        use std::os::unix::fs::PermissionsExt;

        fn ctime_of(p: &Path) -> (i64, i64) {
            use std::os::unix::fs::MetadataExt;
            let md = std::fs::metadata(p).expect("stat 应成功");
            (md.ctime(), md.ctime_nsec())
        }

        let dir = std::env::temp_dir().join(format!("forge-pause-chmod-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录应成功");

        // ── 正对照：确实缺可执行位 ⇒ 必须真的 chmod ⇒ ctime 必须前进 ──
        let needs_fix = dir.join("needs-fix");
        std::fs::write(&needs_fix, b"x").expect("写文件应成功");
        std::fs::set_permissions(&needs_fix, std::fs::Permissions::from_mode(0o644))
            .expect("设 mode 应成功");
        let before = ctime_of(&needs_fix);
        set_executable(&needs_fix).expect("补可执行位应成功");
        assert_eq!(
            std::fs::metadata(&needs_fix).unwrap().permissions().mode() & 0o111,
            0o111,
            "0o644 的文件必须被补上全部三个 x 位（短路只在【已经对了】时才允许生效）"
        );
        // 🔴 2026-09-15：这里原本是 `assert_ne!`（正对照失败 ⇒ panic），改成"探针无判别力 ⇒ SKIP"。
        //
        // 【只陈述观测，不断言因果】在 runner-linux-1（gitlab-runner 14.10.1）与 runner-linux-3
        // （18.7.1）两台的存储环境里**观测到** chmod 不推进 ctime：该测试自引入起，时间窗内
        // 含它的运行 8/8 全部失败。两台能确认的是**不同的 runner 配置**——两台上报的
        // `ip_address` 相同（同出口 NAT），**不能**据此论证是不同宿主机。
        //
        // ⚠️ **根因未定位**（2026-09-15 reviewer 复核）：同一个镜像
        //    （`rust:1.91-slim-bookworm`、overlayfs、root、`/tmp`）在 OrbStack 容器里 ctime
        //    **会**推进（实测 +1.34ms / +0.75ms / +0.89ms；单次对照 +159µs），本机 macOS/APFS
        //    也会 ⇒「CI 容器环境本身不推进 ctime」这个解释**不成立**，那两台的存储栈差异未查明。
        //    ⇒ 本格失败**既不能**推出"被测代码有问题"，**也不能**推出"所有 CI 环境都如此"。
        //
        // ⚠️ 这是【绕过】而不是修复：**CI 上这一格从此不再被验**。
        //    恢复覆盖的候选（reviewer 在同一镜像实测过）：`inotify` + `IN_ATTRIB`——chmod 会
        //    触发该事件、且 chmod 前无残留事件（正对照干净），**与时间戳无关**。
        //    ⚠️ 在那两台 runner 上未验证，且需 raw syscall 或新依赖，属后续项。
        //    （曾想用 inode `i_version`，是死路：Linux 不通过 `stat`/`statx` 把它暴露给用户态，
        //      Rust 的 `MetadataExt` 也没有该字段。）
        //
        // ⚠️ 下面刻意**不走 `eprintln!` 宏**，而是直接写 `std::io::stderr()` 句柄：
        //    `cargo test` 默认捕获的是**宏**的输出，句柄写入不被捕获，所以 CI 日志里真的看得见
        //    （2026-09-15 实测：用宏 ⇒ `SKIP [` 命中 0；用句柄 ⇒ 命中）。
        //    ⚠️ 本文件其余 SKIP 点仍是 `eprintln!`，在默认捕获下同样**不可见**
        //       （`live_tests` 那 3 条已实测）。本次只改了正对照这一处（v0.18.7 要解 CI 阻塞），
        //       其余待统一处理。
        //    （同一形状 `TODO.md:49` 记过一次真实事故：有人据此误判"关键用例真的执行了"。）
        let after = ctime_of(&needs_fix);
        if after == before {
            use std::io::Write;
            let _ = std::io::stderr().write_all(
                format!(
                    "SKIP [探针无判别力]：本环境 chmod 没有推进 ctime（{before:?} → {after:?}）。\n\
                     这条测试用 ctime 观测『有没有发 chmod syscall』；本环境不提供这个信号，\n\
                     所以【这一格给不出结论】，不是被测代码有问题。\n\
                     ⚠️ SKIP 与 pass 在汇总里同形，这行打印是唯一的区别（本文件另一条\n\
                        set_executable_succeeds_for_a_file_owned_by_someone_else... 的 skip 同理）。\n\
                     ⚠️ 观测：runner-linux-1（14.10.1）与 runner-linux-3（18.7.1）两台不推进 ctime；\n\
                        根因未定位（同一镜像在 OrbStack 容器与 macOS/APFS 上都会推进）。\n\
                     待办：改用 inotify + IN_ATTRIB 观测以恢复覆盖（在那两台上尚未验证）。\n"
                )
                .as_bytes(),
            );
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        // ── 被测：mode 已经对了 ⇒ 短路 ⇒ ctime 不许动 ──
        // 这条验证的是"mode 已经对 ⇒ 不发 chmod"这件事本身（用 ctime 观测 syscall 有没有发）。
        // ⚠️ 它**守不住**"短路不许看属主"那个决策：这里的文件是我们自己的、属主天然匹配，
        //    所以任何"属主匹配才短路"的实现同样能过这一条。守那个决策的是 `needs_chmod`
        //    的纯函数单测（不涉及属主、不依赖运行身份）；下面 `/bin/ls` 那条只在非 root
        //    环境下才真的跑到。
        let already_ok = dir.join("already-ok");
        std::fs::write(&already_ok, b"x").expect("写文件应成功");
        std::fs::set_permissions(&already_ok, std::fs::Permissions::from_mode(0o755))
            .expect("设 mode 应成功");
        let before = ctime_of(&already_ok);
        set_executable(&already_ok).expect("已经可执行时应当直接 Ok，不发 chmod");
        assert_eq!(
            ctime_of(&already_ok),
            before,
            "mode 已经 0o755 时不该再发 chmod（幂等短路）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 生产现场复现：**属主不是我们、但已经可执行**的文件，`set_executable` 必须成功返回。
    ///
    /// 2026-09-14 runner-linux-1 的 D2 自检失败就是这一格——文件由 root 上传（属主 root、mode 已经
    /// 0755），旧实现无条件 `chmod` ⇒ `Operation not permitted`，于是这台 runner 不宣称
    /// `job.execution-plan.v1`。**我们没法把临时文件 chown 给别人**（非 root 做不到），所以用
    /// 系统里一个真实的「root 拥有、且对所有身份可执行」的文件来复现。
    ///
    /// ⚠️ 两点刻意的做法：① 只 stat，最多 chmod 到**它已经是的那个 mode**，所以即使整个测试以
    /// root 跑也不会改动这个文件；② 两个 skip 条件**都打印原因**。
    ///
    /// 🔴 **这条测试在 CI 里会自我跳过，不要以为 CI 覆盖了这个决策**（2026-09-14 复核实测）：
    /// `rust-test` job 没有配 `user:` ⇒ 容器里默认 root，而 `/bin/ls` 的属主**也是** root
    /// ⇒ 下面第二个 skip 条件命中、整条测试直接 `return`。而"跳过"和"通过"在测试汇总里长得
    /// 一模一样（本文件那条 `install_places_binary_...` 就是为这个形状补的）。
    /// ⇒ 它证明的是"**生产那个具体现场能被短路**"这个事实，**不是**"这个决策被 CI 守着"。
    /// 守这个决策的是 `needs_chmod` 那个纯函数（其单测不依赖运行身份，见 `needs_chmod_*`）。
    /// 本机（uid=501 / `/bin/ls` uid=0）实测它确实跑到了断言；**CI 上不会**。
    /// ⚠️ "把 CI 改成非 root 跑"也解决不了：root 的 `chmod` 永远成功，**EPERM 这条路在 root
    /// 下结构上就造不出来**——所以这不是"测试写糙了"，而是这类断言本质上要求那个环境。
    #[test]
    fn set_executable_succeeds_for_a_file_owned_by_someone_else_that_is_already_executable() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let candidate = Path::new("/bin/ls");
        let md = match std::fs::metadata(candidate) {
            Ok(md) => md,
            Err(e) => {
                eprintln!("SKIP [不可 stat]：{candidate:?}（{e}）——本环境给不出这一格");
                return;
            }
        };
        let (euid, _) = crate::ownership::current_identity();
        if md.uid() == euid {
            eprintln!(
                "SKIP [属主相同]：{candidate:?} 的属主就是当前进程（uid={euid}）——\
                 这一格要的正是「别人的文件」，属主相同就复现不出 EPERM"
            );
            return;
        }
        if md.permissions().mode() & 0o111 != 0o111 {
            eprintln!(
                "SKIP [并非全员可执行]：{candidate:?} 的 mode 不是三个 x 位齐，这不是要复现的那一格"
            );
            return;
        }
        // 短路生效 ⇒ Ok；短路被去掉、或把"属主匹配"编进短路条件 ⇒ 非属主 chmod EPERM ⇒ 红。
        set_executable(candidate).expect(
            "属主不是我们、但已经全员可执行的文件不该再 chmod——生产上(runner-linux-1)就是这一格 EPERM",
        );
    }
}

/// 对着**真 daemon** 的活体验收。
///
/// 🔴 最有价值的是**反例那一条**：一个"只判 start 返回值"或"自检镜像自带 pause"的实现，
/// 会在正例上全绿，却在路径写错时同样绿——那样 D2 就只是一句装饰。
/// 所以这里必须**证明自检能失败**（CLAUDE.md §㊸：先问"有没有一个更笨的实现也能通过我这条验收"）。
#[cfg(test)]
mod live_tests {
    use super::*;

    fn pause_bin() -> Option<PathBuf> {
        if let Ok(p) = std::env::var(PAUSE_BIN_ENV) {
            let p = PathBuf::from(p);
            if p.is_file() {
                return Some(p);
            }
        }
        let guess = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../experiments/docker-multistep-spike/build/forge-pause");
        guess.is_file().then_some(guess)
    }

    /// 🔴 **这两条 live 测试必须串行**：它们都走 `self_check`，而它用的容器名与镜像 tag 都是
    /// 按**进程 id** 生成的（`forge-pause-selfcheck-<pid>`）——cargo 让同一个测试二进制里的
    /// 用例并行跑，于是两条用例会互相 `rm -f` 对方的容器/镜像，表现是"单独跑都过、一起跑就红"。
    ///
    /// **这是测试侧的并发，不是生产场景**：`prepare_for_execution_plan` 只在 runner 启动时
    /// 跑一次，同进程内不存在第二次调用。所以修法是给测试加锁，而不是把容器名改成唯一的
    /// （后者要动产品代码去解决一个产品里不存在的问题）。
    static SELF_CHECK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn api_or_skip(case: &str) -> Option<DockerApi> {
        let api = DockerApi::default();
        if let Err(err) = api.version().await {
            eprintln!(
                "SKIP [{case}]：docker daemon 不可达（socket={}）—— {err}",
                api.socket_path().display()
            );
            return None;
        }
        Some(api)
    }

    /// 让 `locate(None)` 走**生产那条查找分支**（runner 可执行文件同级）：把 forge-pause 放到
    /// 测试可执行文件的同级目录。与 `exec/mod.rs` 里同名职责的辅助函数是同一套做法——
    /// 刻意不用 `FORGE_PAUSE_BIN`：`std::env::set_var` 是进程级全局状态，测试并行跑时会互相
    /// 干扰（Rust 2024 还把它标成 unsafe）。
    ///
    /// 先写临时名再 rename（同目录内原子）：两个测试模块会并发走这里，直接 `fs::copy` 覆盖
    /// 会让另一个正在读它的进程看到半截文件。
    fn ensure_pause_binary_next_to_test_executable() -> Option<PathBuf> {
        let sibling = std::env::current_exe().ok()?.with_file_name("forge-pause");
        if sibling.is_file() {
            return Some(sibling);
        }
        let source = pause_bin()?;
        let tmp = sibling.with_extension("copying");
        std::fs::copy(&source, &tmp).ok()?;
        std::fs::rename(&tmp, &sibling).ok()?;
        sibling.is_file().then_some(sibling)
    }

    /// 🔴 **main.rs 启动时调用的就是这一个函数**：locate → install → self_check 一条龙。
    /// 它返回 `Ok` ⇔ 这台 runner 会宣称 `job.execution-plan.v1` ⇔ manager 会把多步 task 派过来。
    /// 所以它必须有一条对着真 daemon 的验收——`install` 与 `self_check` 各自有测试**不能替代**
    /// 这一条：组装顺序写错（例如先 self_check 再 install，容器拿到的还是旧路径）在单独测
    /// 两者时都看不出来。
    #[tokio::test]
    async fn live_prepare_for_execution_plan_runs_locate_install_and_self_check_end_to_end() {
        let _serial = SELF_CHECK_LOCK.lock().await;
        if api_or_skip("prepare").await.is_none() {
            return;
        }
        let Some(_pause) = ensure_pause_binary_next_to_test_executable() else {
            eprintln!("SKIP [prepare]：找不到 forge-pause —— 先跑 experiments/docker-multistep-spike/build-pause.sh");
            return;
        };
        // `root` 直接充当 workspace_root（2026-09-14 修正前这里传的是 `root.join("ws")`，
        // 对应旧的"父目录"语义；现在 workspace_root 本身就是同路径挂载的共享根，
        // 见 `install()` 的修正注释与三台生产实测）。
        let root = std::env::temp_dir().join(format!("forge-pause-prepare-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("建临时 workspace_root 应成功");

        let program = prepare_for_execution_plan(&root)
            .await
            .expect("D2 一条龙应当通过（daemon 可用 + pause 找得到）");
        assert_eq!(program.host_path, root.join(".forge-bin/forge-pause"));
        assert!(program.host_path.is_file());
        assert!(!program.from_env, "这里走的是'runner 可执行文件同级'那条分支，不是环境变量");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 安装：二进制落到 `<workspace_root>/.forge-bin/forge-pause`、带可执行位、内容一致。
    #[tokio::test]
    async fn live_install_places_an_executable_next_to_the_workspace_root() {
        let Some(pause) = pause_bin() else {
            eprintln!(
                "SKIP [install]：找不到 forge-pause —— 先跑 experiments/docker-multistep-spike/build-pause.sh"
            );
            return;
        };
        let root = std::env::temp_dir().join(format!("forge-pause-install-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("建临时 workspace_root 应成功");

        let program = install(&root, &pause).expect("安装应成功");
        assert_eq!(program.host_path, root.join(".forge-bin/forge-pause"));
        assert!(program.host_path.is_file(), "安装后必须真有一个文件");
        assert_eq!(
            std::fs::read(&program.host_path).unwrap(),
            std::fs::read(&pause).unwrap(),
            "装出来的必须与源逐字节一致"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&program.host_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "必须可执行，否则容器里 exec 不起来（mode={mode:o}）"
        );

        // 幂等：再装一次不应报错、也不应改变内容。
        let again = install(&root, &pause).expect("重复安装应成功");
        assert_eq!(again.host_path, program.host_path);
        assert_eq!(
            std::fs::read(&again.host_path).unwrap(),
            std::fs::read(&pause).unwrap()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 **自检必须能失败**。路径写错时（bind 源在 daemon 看来不存在）自检要返回 Err——
    /// 这条是整个 D2 有没有价值的判据，不是"顺带测一下异常分支"。
    #[tokio::test]
    async fn live_self_check_passes_for_a_good_path_and_fails_for_a_bad_one() {
        let _serial = SELF_CHECK_LOCK.lock().await;
        let Some(api) = api_or_skip("self_check").await else {
            return;
        };
        let Some(pause) = pause_bin() else {
            eprintln!("SKIP [self_check]：找不到 forge-pause");
            return;
        };
        let root = std::env::temp_dir().join(format!("forge-pause-check-{}", std::process::id()));
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).expect("建临时 workspace 应成功");

        // 正例：真的能撑起容器。
        let good = install(&ws, &pause).expect("安装应成功");
        match self_check(&api, &good).await {
            Ok(()) => {}
            Err(err) => {
                panic!("自检在正确路径上失败了（先确认本机能跑 docker + pause 是静态的）：{err}")
            }
        }

        // 反例 A：宿主路径根本不存在 ⇒ 走**廉价前置检查**（比容器便宜，先做）。
        let missing = PauseProgram {
            host_path: PathBuf::from("/definitely/no/such/forge-pause"),
            container_path: CONTAINER_PATH.to_string(),
            from_env: false,
        };
        let err = self_check(&api, &missing)
            .await
            .expect_err("路径不存在时自检必须失败");
        assert!(
            err.contains("不是文件"),
            "反例 A 应当由前置检查拦住，实际：{err}"
        );

        // 反例 B（**更重要的那条**）：路径存在、前置检查放行，但里面不是可执行程序。
        // 它才能走到**容器那一层**，证明"start 返回 200 不算数、必须问它还在跑吗"——
        // 也就是 D2 真正要抓的形态：daemon 侧解析出来的东西不是我们以为的那个文件。
        let bogus_dir =
            std::env::temp_dir().join(format!("forge-pause-bogus-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bogus_dir);
        std::fs::create_dir_all(&bogus_dir).expect("建临时目录应成功");
        let bogus = bogus_dir.join("forge-pause");
        std::fs::write(&bogus, b"this is not an executable\n").expect("写伪二进制应成功");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bogus, std::fs::Permissions::from_mode(0o755))
            .expect("设置权限应成功");

        let bad_content = PauseProgram {
            host_path: bogus.clone(),
            container_path: CONTAINER_PATH.to_string(),
            from_env: false,
        };
        let err = self_check(&api, &bad_content)
            .await
            .expect_err("内容不是可执行文件时自检必须失败");
        assert!(
            err.contains("立刻退出"),
            "反例 B 必须由**容器层**发现（说明我们真的问了'它还在跑吗'，而不是只判 start 的返回值），实际：{err}"
        );
        let _ = std::fs::remove_dir_all(&bogus_dir);

        // 自检不留残留物：容器与镜像都要收掉。
        let selfcheck_leftovers = api
            .list_containers_by_label("forge.pause.selfcheck=1")
            .await
            .expect("枚举应成功");
        assert!(
            selfcheck_leftovers.is_empty(),
            "自检不该留下容器，实际剩 {} 个",
            selfcheck_leftovers.len()
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
