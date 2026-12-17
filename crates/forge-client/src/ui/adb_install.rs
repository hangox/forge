//! 「APK 一键安装」（`docs/todo/2026-09-20-Forge-Client-UI-APK-一键安装与参数记忆.md`）：
//! 列出已连接的 Android 设备、把某个已完成的 APK 产物 `adb install` 到选中设备，
//! 可选地在安装成功后用 `adb shell am start -D` 以等待调试器的方式启动它（Debug 启动）。
//!
//! ## 设计要点
//!
//! - **命令构造是纯函数**（[`install_argv`]、[`debug_launch_argv`]、[`devices_argv`]），
//!   执行是薄薄一层 `tokio::process::Command`——与 `reveal_command`/`build_spawn_command`
//!   同一分工：纯函数钉住 argv 形状，单测不需要真的起进程。
//! - **可注入的可执行文件路径**（`UiState::adb_program`），不是 `PATH` 注入：这台 daemon
//!   常驻、多线程处理请求，用线程本地/环境变量做测试覆盖会有 CLAUDE.md §112 一类的竞态
//!   （见 `forge_program` 字段的注释），状态字段没有这个假设。`android_sdk_root_override`
//!   同理——生产读 `ANDROID_HOME`/`ANDROID_SDK_ROOT` 环境变量，测试给一个临时目录，
//!   避免测试并发时读写真实进程环境变量。
//! - **解析器全部是纯函数**（[`parse_adb_devices`]、[`parse_aapt_badging`]、
//!   [`install_succeeded`]），喂各种样例文本单测，不依赖真实 `adb`/`aapt` 二进制。
//! - **Debug 启动失败不能冒充安装失败，也不能被伪装成启动成功**：安装本身成功之后，
//!   Debug 启动的每一步失败（找不到 SDK / 找不到 aapt / 解析包名失败 / `am start` 本身
//!   失败）都各自给出**明确原因**，`attempted: true, ok: false, reason: "…"`；从不静默
//!   把“没启动”说成“启动了”。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::UiState;

/// `adb devices -l` 的超时（本机操作，理应很快；给够裕量应付第一次唤醒 adb server）。
const ADB_DEVICES_TIMEOUT: Duration = Duration::from_secs(10);
/// `adb install` 的超时——大 APK 走 USB2 可能要几十秒，给够裕量。
const ADB_INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
/// `aapt dump badging` 的超时（本机解析一个 APK 的清单，通常几百毫秒到几秒）。
const AAPT_TIMEOUT: Duration = Duration::from_secs(20);
/// `adb shell am start` 的超时。
const ADB_LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);

/// 产物是不是一个 APK——按文件名后缀（不区分大小写），与前端 `isApk()` 同一判据。
///
/// 不判断“这是不是 Android 项目”：一个 job 对应一次构建，产物类型天然互斥，只需要看
/// 这一份产物文件名是不是以 `.apk` 结尾，跟工程 tags/类型无关（已与 team-lead 核实）。
pub(super) fn is_apk_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("apk")).unwrap_or(false)
}

/* ════════════════════════════════════════════════════════════════════════════
 * GET /api/adb/devices
 * ════════════════════════════════════════════════════════════════════════════ */

/// 一台 `adb devices -l` 报出来的设备。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AdbDevice {
    pub(super) serial: String,
    /// `device` / `offline` / `unauthorized` / 其它 adb 报的原始状态字（不认识的一律原样透传，
    /// 界面按“不是 `device` 就不可选”处理，不需要穷举 adb 的状态词表）。
    pub(super) state: String,
    /// `model:` 字段（不总有——老设备/授权前拿不到）。
    pub(super) model: Option<String>,
}

fn devices_argv() -> Vec<std::ffi::OsString> {
    vec!["devices".into(), "-l".into()]
}

/// `adb devices -l` 的纯文本解析。真实输出形如：
/// ```text
/// List of devices attached
/// emulator-5554          device product:sdk_gphone64 model:sdk_gphone64_arm64 device:emu64a transport_id:1
/// R58N30ABCDE             unauthorized usb:1-1 transport_id:2
/// R58N30FFFFF             offline
///
/// ```
/// 找不到 `List of devices attached` 这一行时**返回空列表**（不是报错——那一行缺失通常意味着
/// 调用本身就已经在别处失败了，这个函数只管解析）。
pub(super) fn parse_adb_devices(stdout: &str) -> Vec<AdbDevice> {
    stdout
        .lines()
        .skip_while(|l| l.trim() != "List of devices attached")
        .skip(1)
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let mut parts = line.split_whitespace();
            let serial = parts.next()?.to_string();
            let state = parts.next()?.to_string();
            let model = parts.find_map(|kv| kv.strip_prefix("model:")).map(str::to_string);
            Some(AdbDevice { serial, state, model })
        })
        .collect()
}

pub(super) async fn adb_devices(State(state): State<Arc<UiState>>, headers: HeaderMap) -> Response {
    // adb devices 会真的起一个本机子进程（且可能顺带唤醒/常驻一个 adb server）——跟
    // `selftest` 同一条理由（判据是“这个请求有没有副作用”，不是“它改不改库”），同样要闸。
    if !super::same_origin_write(&headers) {
        return super::csrf_forbidden();
    }
    let mut cmd = tokio::process::Command::new(&state.adb_program);
    cmd.args(devices_argv()).kill_on_drop(true);
    let output = match tokio::time::timeout(ADB_DEVICES_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return super::failure_with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("找不到 adb 可执行文件：{err}"),
                "ADB_NOT_FOUND",
                json!({}),
            );
        }
        Ok(Err(err)) => {
            return super::failure_with_code(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("调用 adb 失败：{err}"),
                "ADB_SPAWN_FAILED",
                json!({}),
            );
        }
        Err(_) => {
            return super::failure_with_code(
                StatusCode::GATEWAY_TIMEOUT,
                "adb devices 超时",
                "ADB_TIMEOUT",
                json!({}),
            );
        }
    };
    if !output.status.success() {
        return super::failure_with_code(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("adb devices 退出码非零：{}", String::from_utf8_lossy(&output.stderr).trim()),
            "ADB_COMMAND_FAILED",
            json!({}),
        );
    }
    let devices = parse_adb_devices(&String::from_utf8_lossy(&output.stdout));
    Json(json!({"ok": true, "devices": devices})).into_response()
}

/* ════════════════════════════════════════════════════════════════════════════
 * POST /api/jobs/{id}/artifacts/{index}/install
 * ════════════════════════════════════════════════════════════════════════════ */

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct InstallRequest {
    serial: String,
    /// `-r`：覆盖安装，保留数据。
    reinstall: bool,
    /// `-d`：允许版本降级。
    allow_downgrade: bool,
    /// `-g`：安装时即授予全部运行时权限。
    grant_permissions: bool,
    /// 安装成功后是否额外发起 Debug 启动（`adb shell am start -D`）。
    launch_debug: bool,
}

/// `adb -s <serial> install [-r] [-d] [-g] <apk路径>` 的 argv（不含程序名本身——
/// 程序名来自 `UiState::adb_program`，可能是生产的 `adb` 也可能是测试的假脚本）。
fn install_argv(serial: &str, apk_path: &Path, req: &InstallRequest) -> Vec<std::ffi::OsString> {
    let mut argv: Vec<std::ffi::OsString> = vec!["-s".into(), serial.into(), "install".into()];
    if req.reinstall {
        argv.push("-r".into());
    }
    if req.allow_downgrade {
        argv.push("-d".into());
    }
    if req.grant_permissions {
        argv.push("-g".into());
    }
    argv.push(apk_path.as_os_str().to_os_string());
    argv
}

/// `adb install` 是否真的成功：**退出码非零**当然是失败；但历史上一些 adb/设备组合会在
/// stdout 打印 `Failure [...]` 之后仍然以退出码 0 收尾（旧协议的已知行为），所以退出码
/// 之外还要看 stdout 有没有那一行。两个条件任意一个成立就判失败。
fn install_succeeded(exit_ok: bool, stdout: &str) -> bool {
    exit_ok && !stdout.contains("Failure [")
}

/// `adb -s <serial> shell am start -D -n <package>/<activity>` 的 argv。
fn debug_launch_argv(serial: &str, package: &str, activity: &str) -> Vec<std::ffi::OsString> {
    vec![
        "-s".into(),
        serial.into(),
        "shell".into(),
        "am".into(),
        "start".into(),
        "-D".into(),
        "-n".into(),
        format!("{package}/{activity}").into(),
    ]
}

/// 从 SDK 根找 `aapt`：`<root>/build-tools/<版本目录>/aapt`。可能有多个版本目录，
/// 按目录名排序取**最大**的那个（约等于最新版本）、且该目录下真的存在 aapt 文件。
/// 找不到 `build-tools` 目录或它下面一个可用的 aapt 都没有 ⇒ `None`。
fn find_aapt(sdk_root: &Path) -> Option<PathBuf> {
    let build_tools_dir = sdk_root.join("build-tools");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&build_tools_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    let aapt_name = if cfg!(windows) { "aapt.exe" } else { "aapt" };
    versions.into_iter().rev().find_map(|dir| {
        let candidate = dir.join(aapt_name);
        candidate.is_file().then_some(candidate)
    })
}

/// `ANDROID_HOME` / `ANDROID_SDK_ROOT` 的解析结果，测试用 `UiState::android_sdk_root_override`
/// 整体短路（避免测试并发读写真实进程环境变量的竞态）。
fn resolve_android_sdk_root(state: &UiState) -> Option<PathBuf> {
    if let Some(p) = &state.android_sdk_root_override {
        return Some(p.clone());
    }
    std::env::var_os("ANDROID_HOME").or_else(|| std::env::var_os("ANDROID_SDK_ROOT")).map(PathBuf::from)
}

/// 从 `aapt dump badging <apk>` 的 stdout 里取 `package: name='…'` 与
/// `launchable-activity: name='…'`。两者都找到才返回 `Some`（少一个就无法拼出
/// `<package>/<activity>`，调用方要把它当“解析失败”处理，不是“凑合用一半”）。
fn parse_aapt_badging(stdout: &str) -> Option<(String, String)> {
    let package = stdout.lines().find_map(|l| l.strip_prefix("package:").and_then(|rest| extract_quoted(rest, "name=")))?;
    let activity = stdout.lines().find_map(|l| l.strip_prefix("launchable-activity:").and_then(|rest| extract_quoted(rest, "name=")))?;
    Some((package, activity))
}

/// 从形如 ` name='com.example.app' versionCode='1' …` 的一段里取某个 `key=` 后面单引号
/// 包着的值。假设值本身不含单引号/空格——真实 aapt 输出里包名与类名都满足这个假设。
fn extract_quoted(rest: &str, key: &str) -> Option<String> {
    rest.split_whitespace().find_map(|token| {
        let v = token.strip_prefix(key)?;
        let v = v.trim_matches('\'');
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// Debug 启动一步步的结果——**每一步失败都带明确原因**，成功与失败在 JSON 里长得不一样
/// （`ok` 字段），永远不会把“没启动”说成“启动了”。
async fn attempt_debug_launch(state: &UiState, serial: &str, apk_path: &Path) -> Value {
    let Some(sdk_root) = resolve_android_sdk_root(state) else {
        return json!({
            "attempted": true, "ok": false,
            "reason": "未找到 Android SDK（未设置 ANDROID_HOME / ANDROID_SDK_ROOT 环境变量）",
        });
    };
    let Some(aapt) = find_aapt(&sdk_root) else {
        return json!({
            "attempted": true, "ok": false,
            "reason": format!("在 {} 下没有找到可用的 aapt（build-tools 里没有匹配的版本目录）", sdk_root.display()),
        });
    };
    let mut cmd = tokio::process::Command::new(&aapt);
    cmd.args(["dump", "badging"]).arg(apk_path).kill_on_drop(true);
    let badging = match tokio::time::timeout(AAPT_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => out,
        Ok(Ok(out)) => {
            return json!({
                "attempted": true, "ok": false,
                "reason": format!("aapt dump badging 失败：{}", String::from_utf8_lossy(&out.stderr).trim()),
            });
        }
        Ok(Err(err)) => {
            return json!({"attempted": true, "ok": false, "reason": format!("调用 aapt 失败：{err}")});
        }
        Err(_) => {
            return json!({"attempted": true, "ok": false, "reason": "aapt dump badging 超时"});
        }
    };
    let Some((package, activity)) = parse_aapt_badging(&String::from_utf8_lossy(&badging.stdout)) else {
        return json!({
            "attempted": true, "ok": false,
            "reason": "解析 APK 包名/入口 Activity 失败（aapt 输出里没有 package/launchable-activity）",
        });
    };
    let mut cmd = tokio::process::Command::new(&state.adb_program);
    cmd.args(debug_launch_argv(serial, &package, &activity)).kill_on_drop(true);
    let launch = match tokio::time::timeout(ADB_LAUNCH_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            return json!({"attempted": true, "ok": false, "package": package, "activity": activity, "reason": format!("调用 adb 失败：{err}")});
        }
        Err(_) => {
            return json!({"attempted": true, "ok": false, "package": package, "activity": activity, "reason": "adb shell am start 超时"});
        }
    };
    let stdout = String::from_utf8_lossy(&launch.stdout);
    let stderr = String::from_utf8_lossy(&launch.stderr);
    // `am start` 即使命令本身 exit 0，也可能在 stdout 里报 "Error:"/"Exception"（activity 不存在、
    // 权限不足等）——跟 `install_succeeded` 同一条理由，退出码不是唯一判据。
    if !launch.status.success() || stdout.contains("Error:") || stdout.contains("Exception") {
        let reason = if !stderr.trim().is_empty() { stderr.trim() } else { stdout.trim() };
        return json!({"attempted": true, "ok": false, "package": package, "activity": activity, "reason": format!("am start 失败：{reason}")});
    }
    json!({"attempted": true, "ok": true, "package": package, "activity": activity})
}

/// 在文件管理器/安装口径上，路径**只**从该 job 自己的事件里读（与 `reveal`/`download_artifact`
/// 同一模型：绝不接受调用方给的路径），且必须真的存在、必须是一个 APK。
pub(super) async fn install_artifact(
    State(state): State<Arc<UiState>>,
    AxumPath((id, index)): AxumPath<(String, u64)>,
    headers: HeaderMap,
    Json(req): Json<InstallRequest>,
) -> Response {
    if !super::same_origin_write(&headers) {
        return super::csrf_forbidden();
    }
    let (dir, _meta) = match super::open_job(&state.home, &id) {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let Some(path) = super::artifact_local_path(&dir, index) else {
        return super::failure(StatusCode::NOT_FOUND, "没有这个产物索引");
    };
    if !is_apk_path(&path) {
        return super::failure_with_code(StatusCode::BAD_REQUEST, "这个产物不是 APK，不能安装", "NOT_AN_APK", json!({}));
    }
    if !path.exists() {
        return super::failure(StatusCode::NOT_FOUND, "产物文件已不存在");
    }
    if req.serial.trim().is_empty() {
        return super::failure_with_code(
            StatusCode::BAD_REQUEST,
            "缺少目标设备序列号",
            "DEVICE_SERIAL_REQUIRED",
            json!({}),
        );
    }

    let mut cmd = tokio::process::Command::new(&state.adb_program);
    cmd.args(install_argv(&req.serial, &path, &req)).kill_on_drop(true);
    let output = match tokio::time::timeout(ADB_INSTALL_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return super::failure_with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("找不到 adb 可执行文件：{err}"),
                "ADB_NOT_FOUND",
                json!({}),
            );
        }
        Ok(Err(err)) => {
            return super::failure_with_code(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("调用 adb 失败：{err}"),
                "ADB_SPAWN_FAILED",
                json!({}),
            );
        }
        Err(_) => {
            return super::failure_with_code(
                StatusCode::GATEWAY_TIMEOUT,
                "adb install 超时",
                "ADB_TIMEOUT",
                json!({}),
            );
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !install_succeeded(output.status.success(), &stdout) {
        let reason = if !stderr.trim().is_empty() { stderr.trim() } else { stdout.trim() };
        return super::failure_with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("安装失败：{reason}"),
            "INSTALL_FAILED",
            json!({"stdout": stdout, "stderr": stderr}),
        );
    }

    // 安装已经成功——从这里开始，Debug 启动的任何失败都**不能**倒过去否定安装结果。
    let launch = if req.launch_debug { attempt_debug_launch(&state, &req.serial, &path).await } else { json!(null) };

    Json(json!({"ok": true, "installed": true, "stdout": stdout, "launch": launch})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_apk_path_matches_suffix_case_insensitively() {
        assert!(is_apk_path(Path::new("/a/b/app-debug.apk")));
        assert!(is_apk_path(Path::new("/a/b/APP-DEBUG.APK")));
        assert!(!is_apk_path(Path::new("/a/b/app.aab")));
        assert!(!is_apk_path(Path::new("/a/b/apk")));
        assert!(!is_apk_path(Path::new("/a/b/no-extension")));
    }

    #[test]
    fn install_argv_shape_is_pinned() {
        let req = InstallRequest { serial: "R58N".into(), reinstall: true, allow_downgrade: false, grant_permissions: true, launch_debug: false };
        let argv = install_argv("R58N", Path::new("/tmp/app.apk"), &req);
        assert_eq!(argv, vec!["-s", "R58N", "install", "-r", "-g", "/tmp/app.apk"]);
    }

    #[test]
    fn install_argv_omits_all_flags_when_all_false() {
        let req = InstallRequest { serial: "X".into(), ..Default::default() };
        let argv = install_argv("X", Path::new("/a.apk"), &req);
        assert_eq!(argv, vec!["-s", "X", "install", "/a.apk"]);
    }

    #[test]
    fn install_argv_includes_all_three_flags_in_fixed_order() {
        let req = InstallRequest { serial: "X".into(), reinstall: true, allow_downgrade: true, grant_permissions: true, launch_debug: false };
        let argv = install_argv("X", Path::new("/a.apk"), &req);
        assert_eq!(argv, vec!["-s", "X", "install", "-r", "-d", "-g", "/a.apk"]);
    }

    #[test]
    fn debug_launch_argv_shape_is_pinned() {
        let argv = debug_launch_argv("R58N", "com.example.app", "com.example.app.MainActivity");
        assert_eq!(argv, vec!["-s", "R58N", "shell", "am", "start", "-D", "-n", "com.example.app/com.example.app.MainActivity"]);
    }

    #[test]
    fn devices_argv_shape_is_pinned() {
        assert_eq!(devices_argv(), vec!["devices", "-l"]);
    }

    #[test]
    fn install_succeeded_requires_zero_exit_and_no_failure_line() {
        assert!(install_succeeded(true, "Success\n"));
        assert!(!install_succeeded(false, "Success\n"), "非零退出码必须判失败，哪怕 stdout 说成功");
        assert!(!install_succeeded(true, "Failure [INSTALL_FAILED_ALREADY_EXISTS]\n"), "旧 adb 即使 exit 0 也要认 stdout 里的 Failure 行");
        assert!(!install_succeeded(false, "Failure [INSTALL_FAILED_ALREADY_EXISTS]\n"));
    }

    #[test]
    fn parse_adb_devices_handles_mixed_states_and_missing_model() {
        let stdout = "List of devices attached\nemulator-5554\t\tdevice product:sdk_gphone64 model:sdk_gphone64_arm64 device:emu64a transport_id:1\nR58N30ABCDE\t\tunauthorized usb:1-1 transport_id:2\nR58N30FFFFF\t\toffline\n\n";
        let devices = parse_adb_devices(stdout);
        assert_eq!(
            devices,
            vec![
                AdbDevice { serial: "emulator-5554".into(), state: "device".into(), model: Some("sdk_gphone64_arm64".into()) },
                AdbDevice { serial: "R58N30ABCDE".into(), state: "unauthorized".into(), model: None },
                AdbDevice { serial: "R58N30FFFFF".into(), state: "offline".into(), model: None },
            ]
        );
    }

    #[test]
    fn parse_adb_devices_empty_output_is_empty_list() {
        assert_eq!(parse_adb_devices(""), Vec::<AdbDevice>::new());
    }

    #[test]
    fn parse_adb_devices_header_only_is_empty_list() {
        assert_eq!(parse_adb_devices("List of devices attached\n\n"), Vec::<AdbDevice>::new());
    }

    #[test]
    fn parse_adb_devices_missing_header_is_empty_list() {
        // 没有那一行头 ⇒ 解析不出任何设备（不是把随便什么行当成设备行）。
        assert_eq!(parse_adb_devices("adb server version mismatch\nkilling...\n"), Vec::<AdbDevice>::new());
    }

    #[test]
    fn parse_adb_devices_single_device_no_dash_l_extras() {
        // 没带 `-l` 时（或设备没有额外字段）每行只有 serial + state 两列。
        let devices = parse_adb_devices("List of devices attached\nemulator-5554\tdevice\n");
        assert_eq!(devices, vec![AdbDevice { serial: "emulator-5554".into(), state: "device".into(), model: None }]);
    }

    #[test]
    fn parse_aapt_badging_extracts_package_and_launchable_activity() {
        let stdout = "package: name='com.example.app' versionCode='1' versionName='1.0' platformBuildVersionName='14'\nsdkVersion:'24'\ntargetSdkVersion:'34'\nlaunchable-activity: name='com.example.app.MainActivity'  label='' icon=''\n";
        assert_eq!(parse_aapt_badging(stdout), Some(("com.example.app".to_string(), "com.example.app.MainActivity".to_string())));
    }

    #[test]
    fn parse_aapt_badging_missing_launchable_activity_is_none() {
        // 有些 APK（库/无 launcher activity 的模块）没有这一行——不能凑出 package/activity，
        // 必须整体判失败，不能只给包名。
        let stdout = "package: name='com.example.lib' versionCode='1'\n";
        assert_eq!(parse_aapt_badging(stdout), None);
    }

    #[test]
    fn parse_aapt_badging_missing_package_is_none() {
        let stdout = "launchable-activity: name='com.example.app.MainActivity'\n";
        assert_eq!(parse_aapt_badging(stdout), None);
    }

    #[test]
    fn parse_aapt_badging_empty_is_none() {
        assert_eq!(parse_aapt_badging(""), None);
    }

    #[test]
    fn find_aapt_picks_the_lexicographically_greatest_version_dir() {
        let root = std::env::temp_dir().join(format!("forge-adb-find-aapt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bt = root.join("build-tools");
        std::fs::create_dir_all(bt.join("33.0.0")).unwrap();
        std::fs::create_dir_all(bt.join("34.0.0")).unwrap();
        // 只有旧版本目录里真的放了 aapt 文件——即便 34.0.0 目录存在但里面没有 aapt，
        // 也不能选它（“目录存在”不等于“aapt 存在”）。
        std::fs::write(bt.join("33.0.0").join("aapt"), b"").unwrap();
        let found = find_aapt(&root).unwrap();
        assert_eq!(found, bt.join("33.0.0").join("aapt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_aapt_returns_none_when_build_tools_dir_absent() {
        let root = std::env::temp_dir().join(format!("forge-adb-find-aapt-absent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(find_aapt(&root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_aapt_returns_none_when_no_version_dir_has_aapt() {
        let root = std::env::temp_dir().join(format!("forge-adb-find-aapt-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("build-tools").join("34.0.0")).unwrap();
        assert_eq!(find_aapt(&root), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
