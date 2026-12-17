//! 协助方本机缓存的 joinerToken（docs/design/36 §10）。
//!
//! `--manager` 只需第一次提供：首次加入成功后把 `{sid, managerUrl, joinerToken}` 存到
//! `~/.forge/debug-joins/<sid>.json`（**0600**），之后 `exec` 自动读它。
//!
//! # 这个文件里装着什么，以及为什么权限是承重的
//!
//! `joinerToken` 是 manager 在首次绑定时发给协助方的一次性凭据。**谁拿到它，谁就能接着
//! 用这个会话**（会话已被别人占用时 manager 靠它区分"还是同一个人"和"另一个人拿同样的码
//! 来了"——§7.1 的 409 分支）。它不等于密钥（推不出连接密钥、解不开任何帧），但它足以
//! 让持有者在会话存活期内持续加入。
//!
//! ⇒ 目录 0700、文件 0600，与审计日志同一套（`audit.rs` 的 `create_dir_private`/
//! `set_file_private` 在这里是**复制的**，不共享：两处的权限语义各自独立地重要，共享一个
//! 私有 helper 会让"改了一处影响另一处"这件事不再显式）。⚠️ 测试断言两条路径的权限，
//! 免得它们悄悄漂移成不同的取值。
//!
//! # 为什么 `Debug` 要手写
//!
//! 与 `code::SecretKey` 同一个理由（那边模块头写得更细）：派生 `Debug` 会让任何一次
//! `dbg!`、任何一条 `tracing::debug!("{record:?}")`、任何一个上层的 `#[derive(Debug)]`
//! 在**没人有意打印它**的情况下把 joinerToken 带进日志。手写之后这条路径从"要人记得别打"
//! 变成"结构上打不出来"。
//!
//! # sid 参与文件名 ⇒ 必须先校验
//!
//! `<sid>.json` 里的 sid 是**协助方命令行给的**，是外部输入。不校验就拼路径等于开了一条
//! 任意路径写入（`forge debug exec '../../../../.ssh/authorized_keys' -- …`）。所以这里
//! 一律先过 [`code::parse_sid`]，它是全仓唯一那个"只放行字母表内 6 个字符"的实现。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::code::parse_sid;
use crate::config::global::forge_home;

/// 一条已保存的加入凭据。**字段名进文件**，改它们等于让老文件读不出来。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinRecord {
    pub sid: String,
    /// manager 的 base URL（`https://…`），下次不带 `--manager` 时用它。
    pub manager_url: String,
    /// 首次绑定后 manager 下发的凭据。**是秘密**，见模块头。
    pub joiner_token: String,
}

/// 见模块头"为什么 `Debug` 要手写"。
impl std::fmt::Debug for JoinRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinRecord")
            .field("sid", &self.sid)
            .field("managerUrl", &self.manager_url)
            .field("joinerToken", &"<redacted>")
            .finish()
    }
}

/// 加入记录目录：`~/.forge/debug-joins/`。
pub fn joins_dir() -> Result<PathBuf> {
    Ok(forge_home()?.join("debug-joins"))
}

/// `<sid>` 对应的记录文件路径。**先校验 sid 再拼路径**（见模块头）。
pub fn path_for(sid: &str) -> Result<PathBuf> {
    let sid = parse_sid(sid).with_context(|| format!("配对码里的会话 id 非法: {sid:?}"))?;
    Ok(joins_dir()?.join(format!("{sid}.json")))
}

/// 读一条已保存的记录。
///
/// 文件不在时给的错误**必须能告诉用户下一步做什么**（"先跑一次带 `--manager` 的 info"），
/// 而不是"文件不存在"——这条路径上唯一正常的走法就是"第一次没提供 `--manager`"。
pub fn load(sid: &str) -> Result<JoinRecord> {
    let path = path_for(sid)?;
    let raw = std::fs::read_to_string(&path).map_err(|err| {
        anyhow::anyhow!(
            "找不到这个会话的加入记录 {}（{err}）。第一次使用请带上 --manager <manager 地址>，\
             成功之后就不用再带了",
            path.display()
        )
    })?;
    let record: JoinRecord = serde_json::from_str(&raw)
        .with_context(|| format!("加入记录 {} 解析失败（文件可能被改坏了）", path.display()))?;
    // 🔴 文件名里的 sid 与文件内容的 sid 不一致 ⇒ 这个文件是错的。
    // 不检查的话，症状是"用 A 的凭据连上了 B 会话"，而 manager 那边报的是 409 taken——
    // 一个看起来像"码被别人用了"的错误，实际根因在本机的一个被改错的文件上。
    if record.sid != parse_sid(sid)? {
        anyhow::bail!(
            "加入记录 {} 里写的 sid 是 {}，与文件名不一致——这个文件被改过或用错了",
            path.display(),
            record.sid
        );
    }
    Ok(record)
}

/// 写一条记录（覆盖同名文件）。目录不存在则创建（0700），文件 0600。
pub fn save(record: &JoinRecord) -> Result<PathBuf> {
    let path = path_for(&record.sid)?;
    let dir = joins_dir()?;
    create_dir_private(&dir)?;
    let json = serde_json::to_string_pretty(record).context("序列化加入记录失败")?;
    // ⚠️ **不写成 `create_new(true)`**：同一个会话用不同的 `--manager` 重试是正常操作，
    // 报错反而会挡住用户。但**必须在写完之后重置权限**——`File::create` 走的是 umask，
    // 而 umask 是 022 时新文件是 0644，任何人都读得到那枚 token。
    std::fs::write(&path, json).with_context(|| format!("写 {} 失败", path.display()))?;
    set_file_private(&path)?;
    Ok(path)
}

#[cfg(unix)]
fn create_dir_private(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.exists() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("创建 {} 失败", dir.display()))
}

#[cfg(not(unix))]
fn create_dir_private(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("创建 {} 失败", dir.display()))
}

#[cfg(unix)]
fn set_file_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("设置 {} 权限失败", path.display()))
}

#[cfg(not(unix))]
fn set_file_private(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 🔴 **路径穿越被挡在拼路径之前**——这条是模块头那段的落地判据。
    ///
    /// mutation 自检：把 `path_for` 里的 `parse_sid` 换成"直接用 sid"，这条变红，而
    /// `保存与读取往返` 仍然绿（那一条用的本来就是合法 sid）——两条各自守着不同的东西。
    #[test]
    fn 非法_sid_拼不出路径() {
        for evil in ["../evil", "..", "ab/cd", "ABCDEF/", "ABCDE", "ABCDEFG"] {
            assert!(path_for(evil).is_err(), "🔴 {evil:?} 被用来拼路径了");
        }
        // 正对照：合法 sid 必须拼得出，且**落在 debug-joins 目录下**（不是别处）
        let ok = path_for("7kq2mz").expect("合法 sid 应当能拼路径");
        assert!(ok.ends_with("debug-joins/7KQ2MZ.json"), "实际 {}", ok.display());
    }

    #[test]
    fn 保存与读取往返() {
        // 用 `FORGE_HOME` 覆盖会改进程级环境变量（与别的用例打架），所以这里直接测
        // 序列化契约 + 路径推导，落盘那一半由 `tests/debug_session_e2e.rs` 在子进程里跑
        // （那边能安全地设 `FORGE_HOME`）。**这不是偷懒**：`save` 的落盘行为里唯一
        // 值得钉的是"文件权限 0600"，而那条在真实家目录上跑才有意义。
        let record = JoinRecord {
            sid: "7KQ2MZ".to_owned(),
            manager_url: "https://forge-manager.example".to_owned(),
            joiner_token: "tok_secret".to_owned(),
        };
        let json = serde_json::to_string(&record).expect("序列化失败");
        let value: serde_json::Value = serde_json::from_str(&json).expect("不是合法 JSON");
        // 字段名进文件，逐个钉住（改了就读不出老文件）
        for key in ["sid", "managerUrl", "joinerToken"] {
            assert!(value.get(key).is_some(), "缺字段 {key}：{json}");
        }
        let back: JoinRecord = serde_json::from_str(&json).expect("反序列化失败");
        assert_eq!(back, record);
    }

    /// 🔴 **Debug 不许泄露 joinerToken**——与 `code.rs` 的 `debug_不打印密钥内容` 同一条
    /// 纪律，作用在另一个秘密上。派生 `Debug` 就会红。
    #[test]
    fn debug_不打印_joiner_token() {
        let record = JoinRecord {
            sid: "7KQ2MZ".to_owned(),
            manager_url: "https://forge-manager.example".to_owned(),
            joiner_token: "tok_VERYSECRET".to_owned(),
        };
        let rendered = format!("{record:?}");
        assert!(!rendered.contains("VERYSECRET"), "Debug 输出里出现了 token：{rendered}");
        assert!(rendered.contains("7KQ2MZ"), "sid 应当可见（排障时要看）");
        assert!(rendered.contains("forge-manager.example"), "managerUrl 应当可见");
    }
}
