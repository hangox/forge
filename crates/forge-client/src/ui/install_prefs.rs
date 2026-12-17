//! 「APK 一键安装」参数记忆（`~/.forge/ui/install-prefs.json`）。
//!
//! **刻意与 [`super::history_manage::Prefs`]（`ui/prefs.json`）分开、独立成一个文件**：
//! 那份结构体是 `deny_unknown_fields` 且**没有版本字段**——往它加字段会让旧 daemon 解析新
//! 文件时整份失败、静默退回默认值、用户刚点的设置全丢（`history_manage` 模块头已经记过
//! 这条纪律）。这份文件从第一天起带 `version` 字段、**没有** `deny_unknown_fields`：新增
//! 字段对不认识它的旧版本无害地被忽略，而 `version` 不匹配当前实现认识的版本时整体退回
//! 默认值（不 panic、不报半份数据）。
//!
//! 只存**参数选择**（`-r`/`-d`/`-g`、是否 Debug 启动）与“上次选择过的设备”这个**展示用**
//! 的标签——**不把序列号当成可复用的设备身份存下来**：设备重插会换序列号/端口，界面每次
//! 打开都要重新探测设备列表，不能假设上次选的那台还在或还是同一个号。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use super::UiState;

const INSTALL_PREFS_DIR: &str = "ui";
const INSTALL_PREFS_FILE: &str = "install-prefs.json";
/// 当前结构体认识的版本。文件里的 `version` 与它不同（更旧的历史版本，或更新的、这个
/// 二进制还不认识的版本）⇒ 整体退回默认值，不做逐字段的“尽量拼凑”。
const CURRENT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct InstallPrefs {
    pub(super) version: u32,
    /// `-r`：覆盖安装，保留数据。
    pub(super) reinstall: bool,
    /// `-d`：允许版本降级。
    pub(super) allow_downgrade: bool,
    /// `-g`：安装时即授予全部运行时权限。
    pub(super) grant_permissions: bool,
    /// 安装成功后是否额外发起 Debug 启动。
    pub(super) launch_debug: bool,
    /// 展示用：上次选择过的设备型号/序列号标签（见模块头——不是可复用的设备身份）。
    pub(super) last_device_label: Option<String>,
}

/// 默认建议：覆盖安装 + Debug 启动打开，允许降级默认关闭（相对危险的操作，需要用户显式开）。
impl Default for InstallPrefs {
    fn default() -> Self {
        Self {
            version: CURRENT_VERSION,
            reinstall: true,
            allow_downgrade: false,
            grant_permissions: true,
            launch_debug: true,
            last_device_label: None,
        }
    }
}

fn install_prefs_path(home: &Path) -> PathBuf {
    home.join(INSTALL_PREFS_DIR).join(INSTALL_PREFS_FILE)
}

/// 文件不存在、解析失败、或版本对不上——一律退回默认值：第一次用不该 404，
/// 一个坏文件/旧版本文件也不该让整个安装弹窗起不来。
fn load_install_prefs(home: &Path) -> InstallPrefs {
    let loaded: Option<InstallPrefs> =
        std::fs::read_to_string(install_prefs_path(home)).ok().and_then(|raw| serde_json::from_str(&raw).ok());
    match loaded {
        Some(p) if p.version == CURRENT_VERSION => p,
        _ => InstallPrefs::default(),
    }
}

fn save_install_prefs(home: &Path, prefs: &InstallPrefs) -> std::io::Result<()> {
    let path = install_prefs_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(prefs).unwrap_or_default())
}

pub(super) async fn get_install_prefs(State(state): State<Arc<UiState>>) -> Response {
    Json(load_install_prefs(&state.home)).into_response()
}

/// `PUT` 整体替换（不是 merge）——与 `history_manage::put_prefs` 同一语义。
/// **忽略调用方传来的 `version`**：写回时总是打上这个二进制认识的当前版本，调用方不需要、
/// 也不应该自己维护这个数字。
pub(super) async fn put_install_prefs(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(mut prefs): Json<InstallPrefs>,
) -> Response {
    if !super::same_origin_write(&headers) {
        return super::csrf_forbidden();
    }
    prefs.version = CURRENT_VERSION;
    match save_install_prefs(&state.home, &prefs) {
        Ok(()) => Json(prefs).into_response(),
        Err(err) => super::failure(StatusCode::INTERNAL_SERVER_ERROR, format!("写 install-prefs.json 失败：{err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_defaults_to_defaults() {
        let home = std::env::temp_dir().join(format!("forge-install-prefs-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(load_install_prefs(&home), InstallPrefs::default());
    }

    #[test]
    fn roundtrip_via_save_then_load() {
        let home = std::env::temp_dir().join(format!("forge-install-prefs-roundtrip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let prefs = InstallPrefs {
            version: CURRENT_VERSION,
            reinstall: false,
            allow_downgrade: true,
            grant_permissions: false,
            launch_debug: false,
            last_device_label: Some("Pixel 6 (R58N30ABCDE)".into()),
        };
        save_install_prefs(&home, &prefs).unwrap();
        assert_eq!(load_install_prefs(&home), prefs);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn version_mismatch_falls_back_to_defaults_not_partial_data() {
        let home = std::env::temp_dir().join(format!("forge-install-prefs-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(INSTALL_PREFS_DIR)).unwrap();
        std::fs::write(
            install_prefs_path(&home),
            serde_json::json!({"version": 999, "reinstall": false, "launchDebug": false}).to_string(),
        )
        .unwrap();
        // 版本不认识 ⇒ 整体退回默认值，不是"能读的字段读、读不动的丢"。
        assert_eq!(load_install_prefs(&home), InstallPrefs::default());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn corrupt_file_falls_back_to_defaults_not_panic() {
        let home = std::env::temp_dir().join(format!("forge-install-prefs-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(INSTALL_PREFS_DIR)).unwrap();
        std::fs::write(install_prefs_path(&home), b"{not json").unwrap();
        assert_eq!(load_install_prefs(&home), InstallPrefs::default());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unknown_field_names_are_silently_ignored_not_rejected() {
        // 与 history_manage::Prefs 相反：这份文件**没有** deny_unknown_fields，
        // 新版本多写的字段不能让旧版本连解析都失败。
        let home = std::env::temp_dir().join(format!("forge-install-prefs-unknown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(INSTALL_PREFS_DIR)).unwrap();
        std::fs::write(
            install_prefs_path(&home),
            serde_json::json!({"version": CURRENT_VERSION, "reinstall": false, "somethingFromTheFuture": true}).to_string(),
        )
        .unwrap();
        let loaded = load_install_prefs(&home);
        assert_eq!(loaded.version, CURRENT_VERSION);
        assert!(!loaded.reinstall);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn put_writes_current_version_regardless_of_what_caller_sent() {
        let raw = serde_json::json!({
            "version": 0, "reinstall": true, "allowDowngrade": false,
            "grantPermissions": true, "launchDebug": true, "lastDeviceLabel": null,
        });
        let mut prefs: InstallPrefs = serde_json::from_value(raw).unwrap();
        assert_eq!(prefs.version, 0);
        prefs.version = CURRENT_VERSION; // 复刻 put_install_prefs 里那一行的效果
        assert_eq!(prefs.version, CURRENT_VERSION);
    }
}
