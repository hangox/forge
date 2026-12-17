//! 平台专有行为。**其它平台一律编译成 no-op**，不改变既有行为。
//!
//! 目前只有一件事：macOS 的本地网络隐私（LNP）回退——见 [`macos::lnp`]。

#[cfg(target_os = "macos")]
pub mod macos;

/// `forge run` 入口调用的那一下。macOS 之外是**空函数**（连编译产物都没有）。
///
/// 语义见 `macos::lnp::ensure_local_network_access_or_respawn`：
/// 它可能**不返回**（父进程在这里 `exit`），返回就表示"本进程可以继续往下走"。
#[cfg(target_os = "macos")]
pub fn ensure_local_network_access_or_respawn() {
    macos::lnp::ensure_local_network_access_or_respawn();
}

#[cfg(not(target_os = "macos"))]
pub fn ensure_local_network_access_or_respawn() {}

/// 失败时要不要给用户补一句话。
///
/// macOS：`EHOSTUNREACH(65)` 既可能是「被本地网络权限拦了」，也可能是「目标真的不可达」，
/// **errno 一模一样**。而自检刚刚判过一次，所以我们分得出来——见 [`macos::lnp::hint_for_failure`]。
/// 其它平台没有这项权限，恒为 `None`。
#[cfg(target_os = "macos")]
pub fn failure_hint(err_text: &str) -> Option<&'static str> {
    macos::lnp::hint_for_failure(err_text)
}

#[cfg(not(target_os = "macos"))]
pub fn failure_hint(_err_text: &str) -> Option<&'static str> {
    None
}
