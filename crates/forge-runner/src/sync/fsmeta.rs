//! 落盘时的文件系统元数据处理：mode 安全性校验、路径穿越（tar slip）校验、mtime/mode
//! 设置。docs/runner/01「三条路径必须结果一致：changeset / 全量 tar / git checkout」——
//! 这里是 changeset（`sync/changeset.rs`）与全量 tar（`sync/full.rs`）两条路径共用的部分。
//! git checkout 那条留给 git-* 批次；如果那批也需要同样的 mode 校验，届时复用这里，
//! 不是这批就预先接好一个还没有调用者的分支。

use std::path::{Path, PathBuf};

/// setuid(0o4000)/setgid(0o2000)/sticky(0o1000) 任一位非零，或超出 0o777 表示范围 → 不安全。
pub fn is_safe_mode(mode: i64) -> bool {
    (0..=0o777).contains(&mode) && (mode & 0o7000) == 0
}

/// tar slip 防护：拒绝含 `..` 段、拒绝绝对路径。跟 `sync::validate_project_name` 是同一类
/// 检查，但这里的对象是 tar 里单个条目的路径，不是 project 名——分开写因为报错的
/// 错误码/上下文不同（这里是 422，project 名是端点入口的 400），共用一个函数反而混淆语义。
pub fn validate_entry_path(path: &str) -> Result<(), ()> {
    if path.is_empty() {
        return Err(());
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return Err(());
    }
    for comp in p.components() {
        if matches!(comp, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_)) {
            return Err(());
        }
    }
    Ok(())
}

/// `validate_entry_path` 已经在调用点拒绝过不安全路径，这里只是把 `&str` 转成
/// 平台路径分隔符对应的 `PathBuf`——两步分开是因为"校验"和"转换"是不同职责，
/// 校验失败要能报出具体错误，转换不需要再失败一次。
pub fn sanitize_relative(path: &str) -> PathBuf {
    PathBuf::from(path)
}

/// docs/design/26 阶段 2（任务 1，2026-09-07）：symlink 的目标字符串是**真实的路径穿越面**
/// ——一个符号链接可以指向 `../../../etc/passwd`，之后任何"跟随这个链接读文件"的代码
/// 都会读到 workspace 之外的内容。这个函数判断"如果在 `symlink_rel_path` 这个位置创建
/// 一个目标是 `target` 的符号链接，它解析后会不会落在 workspace 根目录之外"。
///
/// **只做纯路径分量运算，不碰文件系统**——不 `canonicalize`、不 `stat`、不要求目标存在
/// （POSIX 允许符号链接指向一个尚不存在的路径，这是正常语义，不能因为"目标现在还不存在"
/// 就拒绝）。做法：把 `symlink_rel_path` 的父目录当成一个"深度"（合法，因为
/// `symlink_rel_path` 本身已经过 `validate_entry_path` 校验、不含 `..`），从这个深度出发
/// 逐个消化 `target` 的路径分量——遇到 `..` 就把深度减一，深度一旦变成负数就说明这一步
/// 会越过 workspace 根，判定为逃逸；绝对路径直接判定为逃逸（不管深度多少，都能靠一个
/// 绝对路径完全脱离 workspace）。
///
/// **不检测循环 target（`a -> b -> a`）**：不是遗漏，是这条同步链路里没有任何代码会
/// *跟随*符号链接去读它指向的内容（`full.rs`/`changeset.rs` 只是把 `target` 这个字符串
/// 原样落成一个符号链接文件，不 `open()`/`read()` 它指向的路径）——一个循环 target
/// 在这里只是一个完全惰性的字符串，不会造成无限循环，不需要为它单独设计检测逻辑。
///
/// 🔴 **深度归零就拒绝，不 clamp——这不是图省事的简化，是这个坐标系下唯一正确的选择**
/// （2026-09-07 独立复核推导过这一点，记在这里免得下一个读者也怀疑一遍）。产物拉取方向
/// 的参考实现（`exec/native_artifact.rs::assert_symlink_stays_in_scope`）操作的是**真实
/// 文件系统绝对路径**，那个坐标系里"到根就不再弹 `..`"（`lexical_normalize` 的
/// `if !acc.pop() { acc.push("..") }`）是对的——因为 `/..` 在真实文件系统里本来就等于
/// `/`，clamp 在那里精确对应 POSIX 语义。**但这里的"workspace 根"不是文件系统真正的
/// 根**，它上面还有真实存在的宿主机父目录（workspace 是某个更大目录树里的一个子目录）。
/// 如果照搬"clamp 不拒绝"的语义，`depth` 触底后继续吃 `..` 会被当成"停在原地"而不是
/// "已经开始往workspace 外走"，从而把一个**实际会指向宿主机真实父目录**的 target
/// 误判为安全——这正是这次要防的路径穿越。⇒ 在"跳出去还有东西"的坐标系里，唯一
/// 正确的做法是深度一旦耗尽就立刻判定逃逸，不能 clamp。
pub fn is_symlink_target_within_workspace(symlink_rel_path: &str, target: &str) -> bool {
    if Path::new(target).is_absolute() {
        return false;
    }
    let parent_depth = Path::new(symlink_rel_path).parent().map(|p| p.components().count()).unwrap_or(0) as i64;
    let mut depth = parent_depth;
    for comp in Path::new(target).components() {
        match comp {
            std::path::Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return false,
        }
    }
    true
}

pub fn set_mtime(path: &Path, mtime_ms: u64) -> anyhow::Result<()> {
    let mtime = filetime::FileTime::from_unix_time((mtime_ms / 1000) as i64, ((mtime_ms % 1000) * 1_000_000) as u32);
    filetime::set_file_mtime(path, mtime).map_err(|e| anyhow::anyhow!("设置 mtime 失败 {}: {e}", path.display()))
}

pub fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| anyhow::anyhow!("设置 mode 失败 {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_safe_mode_rejects_setuid_setgid_sticky_and_out_of_range() {
        assert!(is_safe_mode(0o755));
        assert!(is_safe_mode(0o644));
        assert!(is_safe_mode(0));
        assert!(!is_safe_mode(0o4755), "setuid 必须被拒绝");
        assert!(!is_safe_mode(0o2755), "setgid 必须被拒绝");
        assert!(!is_safe_mode(0o1755), "sticky 必须被拒绝");
        assert!(!is_safe_mode(0o1000), "超出 0o777 表示范围必须被拒绝");
        assert!(!is_safe_mode(-1), "负数必须被拒绝");
    }

    #[test]
    fn validate_entry_path_rejects_traversal_and_absolute_paths() {
        assert!(validate_entry_path("main/src/Foo.kt").is_ok());
        assert!(validate_entry_path("../etc/passwd").is_err());
        assert!(validate_entry_path("a/../../b").is_err());
        assert!(validate_entry_path("/etc/passwd").is_err());
        assert!(validate_entry_path("").is_err());
    }

    #[test]
    fn symlink_target_within_workspace_allows_the_real_framework_skeleton_shapes() {
        // 真实 iOS framework 骨架的三种写法（design/18 §九 P2 点名的 9 个真正参与构建的
        // symlink）：同级 target、多级相对 target、以及"往上一级、指到 workspace 根附近
        // 的兄弟目录"这种合法但容易被误判成"可疑"的形状。
        assert!(is_symlink_target_within_workspace("Framework.framework/Versions/Current", "A"));
        assert!(is_symlink_target_within_workspace("Framework.framework/Headers", "Versions/Current/Headers"));
        assert!(is_symlink_target_within_workspace("a/link", "../sibling.txt"), "从 a/ 往上一级回到 workspace 根，仍然在 workspace 内");
    }

    #[test]
    fn symlink_target_within_workspace_rejects_absolute_and_escaping_targets() {
        assert!(!is_symlink_target_within_workspace("link", "/etc/passwd"), "绝对路径必须被拒绝，不管深度多少");
        assert!(!is_symlink_target_within_workspace("link", "../etc/passwd"), "在 workspace 根的链接，任何 .. 都会越过根目录");
        assert!(!is_symlink_target_within_workspace("a/b/link", "../../../etc/passwd"), "深度不够、往上跳三级会越过 workspace 根");
    }

    /// §㊸ 自查：边界值必须精确——"深度恰好用完，再多一级就越界"，不能靠一个模糊的
    /// "大概率安全"的启发式蒙混过去。
    #[test]
    fn symlink_target_within_workspace_boundary_is_exact_not_approximate() {
        // a/b/link 的父目录深度是 2（a, b）——恰好两级 .. 回到 workspace 根，这一步本身合法
        // （落在根目录，根目录本身仍然"在 workspace 内"）。
        assert!(is_symlink_target_within_workspace("a/b/link", "../../at-root.txt"));
        // 再多一级 .. 就会越过根目录——必须被拒绝，跟上一条只差一级。
        assert!(!is_symlink_target_within_workspace("a/b/link", "../../../over-the-top.txt"));
    }
}
