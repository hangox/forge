//! native runner facts：真机采集 + 与 manager 逐字节一致的 factsHash。
//!
//! 设计意图（docs/design/18 §4.3）：facts 只能由 runner 在真实环境运行真实命令采集，且 manager
//! 会**重新计算** factsHash 验证（`manager/src/lib/native.ts::nativeFactsHash`），不信任 runner 自报。
//! 因此这里的 canonical factsHash 必须与 manager 的 `stableJson`（递归按键排序 + JSON.stringify +
//! wrapperDigests 按 target 排序 + domain 前缀）逐字节一致，否则心跳会被 manager 拒收（
//! `INVALID_BODY: factsHash 不匹配`）。本模块用一个 golden fixture（manager 侧真实函数对同
//! fixture 算出的 sha256）锁定这个跨语言契约。

use anyhow::{Result, anyhow};
use forge_proto::generated::native_heartbeat_request::NativeHeartbeatRequestFacts;
// 这两行的 gate 与 `compute_facts_hash`/`stable_json` 一致——它们只被那两个函数
// （以及 `collect_macos` 里的 `Value::String`）用到，跟着一起 gate，否则非 macOS 上
// 变成 unused_imports，同样是 clippy error。
#[cfg(any(target_os = "macos", test))]
use serde_json::{Map, Value};
#[cfg(any(target_os = "macos", test))]
use sha2::{Digest, Sha256};

use crate::exec::native_plan::NativeTarget;

use super::catalog::NativeCatalog;

// 🔴 本模块下面这一批 `#[cfg(...)]` 不是风格问题，是 **CI 必须通过 clippy `-D warnings`** 的硬要求：
// 本模块的实质内容（`collect_macos` 及其一串采集函数）全部 `#[cfg(target_os = "macos")]`，
// 所以在 **Linux 上编译时这些辅助项没有任何调用点 ⇒ dead_code / unused_imports ⇒ clippy 报 error**。
// ⚠️ 这个错误 **在 macOS 上永远重现不出来**（那边它们都是活的）——2026-09-02 实测：
// 有人在 macOS 本机跑 `cargo clippy --workspace --all-targets -D warnings` 得到 exit=0，
// 据此判定"已修好"，而 CI（Linux）上它一直红着。
// ⇒ **改动本模块后，验证必须在 Linux 上做**（`docker run rust:1.91-slim-bookworm` 即可），
//   macOS 上的 clippy 通过对这里没有证明力。详见 docs/testing/09 §73。
//
// gate 的选择原则：按"它在哪些配置下真的有调用点"写，不要一律 `#[allow(dead_code)]`——
// 后者会把"将来真的变成死代码"也一起静音掉。

/// `Context`（`.context(...)`）只在 `collect_macos` 里用到，因此跟着它一起 gate。
#[cfg(target_os = "macos")]
use anyhow::Context;

/// 最小实现的 broker/构建身份标识。P1 前没有独立 broker，这是单用户 runner 的诚实占位——
/// 它只是 facts 里一个稳定、被 hash 覆盖的字符串，不代表存在完整 broker 授权链。
///
/// 唯一使用点在 `collect_macos`（构造 facts JSON），所以非 macOS 上没有调用点。
#[cfg(target_os = "macos")]
pub const MINIMAL_BROKER_BUILD_IDENTITY: &str = "forge-native-runner/single-user-v1";

/// 采集一次完整 facts。仅 macOS 有意义；非 macOS 直接失败（main.rs 会 fail-closed 拒绝注册）。
pub fn collect(catalog: &NativeCatalog) -> Result<NativeHeartbeatRequestFacts> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = catalog;
        // 不写 `return`：非 macOS 下另一个 cfg 块整个被编译掉，本块就是函数尾表达式
        // （写了 `return` 会被 clippy::needless_return 判 error，见文件头那段说明）。
        Err(anyhow!("native facts 采集只能在 macOS 主机运行"))
    }
    #[cfg(target_os = "macos")]
    {
        collect_macos(catalog)
    }
}

#[cfg(target_os = "macos")]
fn collect_macos(catalog: &NativeCatalog) -> Result<NativeHeartbeatRequestFacts> {
    let observed_at = now_millis();

    let (os_version, os_build) = os_facts().context("采集 macOS 版本 facts 失败")?;
    let arch = arch_fact()?;
    let (xcode_version, xcode_build_version, developer_dir_slot) = xcode_facts().context("采集 Xcode facts 失败")?;
    let (sdk_version, sdk_build_version) = sdk_facts().context("采集 SDK facts 失败")?;
    let simulator_runtime_installed = simulator_runtime_installed();
    let metal_toolchain_installed = metal_toolchain_installed();
    let (ruby_ready, ruby_version) = ruby_fact();
    let (cocoa_pods_ready, cocoa_pods_version) = cocoa_pods_fact();
    let (signing_ready, certificate_fingerprint) = signing_fact();

    let preflight_health = if !xcode_version.is_empty() && !sdk_version.is_empty() && metal_toolchain_installed {
        "healthy"
    } else {
        "degraded"
    };

    // wrapperDigests：按 target 稳定序上报。manager 侧 nativeWrapperDigest 按 target 查，
    // 不依赖数组顺序；但 factsHash 会把数组排序后再 hash，所以这里顺序无所谓，只求内容对。
    let mut wrapper_digests = Vec::new();
    for target in NativeTarget::all() {
        if let Some(digest) = catalog.digest_of(target) {
            wrapper_digests.push(serde_json::json!({
                "target": target.as_str(),
                "digest": digest,
            }));
        }
    }

    let mut value = serde_json::json!({
        "factRevision": 1,
        "factsHash": "sha256:0000000000000000000000000000000000000000000000000000000000000000", // 占位，下面重算
        "observedAt": observed_at,
        "osVersion": os_version,
        "osBuild": os_build,
        "arch": arch,
        "executorCapability": "native-v1",
        "developerDirSlot": developer_dir_slot,
        "xcodeVersion": xcode_version,
        "xcodeBuildVersion": xcode_build_version,
        "sdkCanonicalName": "iphoneos",
        "sdkProductVersion": sdk_version,
        "sdkProductBuildVersion": sdk_build_version,
        "simulatorRuntimeInstalled": simulator_runtime_installed,
        "metalToolchainInstalled": metal_toolchain_installed,
        "ruby": { "ready": ruby_ready, "version": ruby_version },
        "cocoaPods": { "ready": cocoa_pods_ready, "version": cocoa_pods_version },
        "signing": {
            "ready": signing_ready,
            "certificateFingerprint": certificate_fingerprint,
            "profilesDigest": null,
        },
        "preflightHealth": preflight_health,
        "nativeTargetCatalogRevision": catalog.revision,
        "wrapperDigests": wrapper_digests,
        "brokerBuildIdentity": MINIMAL_BROKER_BUILD_IDENTITY,
    });

    let hash = compute_facts_hash(&value).context("计算 factsHash 失败")?;
    value["factsHash"] = Value::String(hash.clone());

    let facts: NativeHeartbeatRequestFacts = serde_json::from_value(value)
        .context("采集到的 facts 不符合 native heartbeat facts schema")?;
    Ok(facts)
}

/// 从 facts JSON（camelCase wire 形状，含 factsHash 占位）计算 canonical factsHash。
///
/// 与 `manager/src/lib/native.ts::nativeFactsHash` 逐字节一致：剔除 factsHash/observedAt、
/// 插入 domain、wrapperDigests 按 target 排序、递归按键排序 JSON.stringify、sha256。
///
/// 生产调用点只在 `collect_macos`，但**测试在所有平台都跑它**（跨语言 golden fixture 契约），
/// 所以 gate 是 `any(macos, test)` 而不是只 `macos`——只写 `macos` 会让 Linux 上的测试编译失败。
#[cfg(any(target_os = "macos", test))]
pub fn compute_facts_hash(facts_value: &Value) -> Result<String> {
    let obj = facts_value
        .as_object()
        .ok_or_else(|| anyhow!("facts 必须是 JSON object"))?;

    let mut canonical: Map<String, Value> = Map::new();
    canonical.insert("domain".to_string(), Value::String("forge-native-facts-v1".to_string()));
    for (key, val) in obj {
        if key == "factsHash" || key == "observedAt" {
            continue;
        }
        if key == "wrapperDigests" {
            let arr = val
                .as_array()
                .cloned()
                .ok_or_else(|| anyhow!("wrapperDigests 必须是数组"))?;
            let mut sorted = arr;
            sorted.sort_by(|a, b| {
                let ta = a.get("target").and_then(Value::as_str).unwrap_or("");
                let tb = b.get("target").and_then(Value::as_str).unwrap_or("");
                ta.cmp(tb)
            });
            canonical.insert(key.clone(), Value::Array(sorted));
        } else {
            canonical.insert(key.clone(), val.clone());
        }
    }

    let canonical_str = stable_json(&Value::Object(canonical));
    let digest = Sha256::digest(canonical_str.as_bytes());
    Ok(format!("sha256:{digest:x}"))
}

/// manager 侧 `stableJson` 的逐字节复刻：递归按键排序、无空格。
///
/// gate 同 `compute_facts_hash`：生产上只被它调用（macOS），测试在所有平台直接断言它的输出。
#[cfg(any(target_os = "macos", test))]
fn stable_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).expect("字符串 JSON 序列化不应失败"),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(stable_json).collect::<Vec<_>>().join(",")
        ),
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            format!(
                "{{{}}}",
                entries
                    .iter()
                    .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).expect("key 序列化不应失败"), stable_json(v)))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
    }
}

/// 本模块自己的时钟辅助（注意 `crate::exec` 里另有一个同名函数，别混）。
/// 唯一调用点在 `collect_macos`，所以非 macOS 上无调用点。
#[cfg(target_os = "macos")]
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时钟早于 UNIX epoch")
        .as_millis() as u64
}

#[cfg(target_os = "macos")]
fn run_cmd(cmd: &str, args: &[&str]) -> Option<String> {
    run_cmd_diag(cmd, args).ok()
}

/// 与 `run_cmd` 相同，但失败时返回人类可读的诊断（spawn 错误 / 非零退出码 + stderr 摘要），
/// 供「命令失败 = 某个 fact 报 false」的采集点打印 WARN——否则将来零登录/XPC 连不上这类失败
/// 会静默变成 `ready=false`，runner 在线却领不到活，排障时没有任何线索。
#[cfg(target_os = "macos")]
fn run_cmd_diag(cmd: &str, args: &[&str]) -> Result<String, String> {
    match std::process::Command::new(cmd).args(args).output() {
        Err(e) => Err(format!("执行 {cmd} 失败: {e}")),
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let snippet: String = stderr.chars().take(300).collect();
            Err(format!("{cmd} 退出码 {}{}", out.status, if snippet.is_empty() { String::new() } else { format!("（stderr: {snippet}）") }))
        }
    }
}

#[cfg(target_os = "macos")]
fn os_facts() -> Result<(String, String)> {
    let version = run_cmd("sw_vers", &["-productVersion"]).ok_or_else(|| anyhow!("sw_vers 不可用"))?;
    let build = run_cmd("sw_vers", &["-buildVersion"]).ok_or_else(|| anyhow!("sw_vers 不可用"))?;
    Ok((format!("macOS {version}"), build))
}

#[cfg(target_os = "macos")]
fn arch_fact() -> Result<&'static str> {
    match run_cmd("uname", &["-m"]).as_deref() {
        Some("arm64") => Ok("arm64"),
        Some("x86_64") => Ok("x86_64"),
        Some(other) => Err(anyhow!("无法把机器架构映射到 native 协议枚举: {other}")),
        None => Err(anyhow!("uname 不可用")),
    }
}

#[cfg(target_os = "macos")]
fn xcode_facts() -> Result<(String, String, String)> {
    let out = run_cmd("xcodebuild", &["-version"]).ok_or_else(|| anyhow!("xcodebuild 不可用"))?;
    let mut lines = out.lines();
    let version = lines
        .next()
        .and_then(|l| l.strip_prefix("Xcode "))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("解析 Xcode 版本失败: {out}"))?;
    let build = lines
        .next()
        .and_then(|l| l.strip_prefix("Build version "))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("解析 Xcode build 失败: {out}"))?;
    let slot = match run_cmd_diag("xcode-select", &["-p"]) {
        Ok(slot) => slot,
        Err(diag) => {
            // 兜底到默认路径是合理的（只有单 Xcode 的机器 -p 一般不会失败），但不能静默：
            // developerDirSlot 决定 xcodebuild 用哪个 Xcode，错了会导致后续构建指向错误工具链。
            tracing::warn!(error = %diag, "xcode-select -p 失败，兜底到 /Applications/Xcode.app/Contents/Developer");
            "/Applications/Xcode.app/Contents/Developer".to_string()
        }
    };
    Ok((version, build, slot))
}

#[cfg(target_os = "macos")]
fn sdk_facts() -> Result<(String, String)> {
    let version = run_cmd("xcrun", &["--sdk", "iphoneos", "--show-sdk-version"])
        .ok_or_else(|| anyhow!("读取 iphoneos SDK 版本失败"))?;
    let build = run_cmd("xcrun", &["--sdk", "iphoneos", "--show-sdk-build-version"])
        .ok_or_else(|| anyhow!("读取 iphoneos SDK build 失败"))?;
    Ok((version, build))
}

#[cfg(target_os = "macos")]
fn simulator_runtime_installed() -> bool {
    match run_cmd_diag("xcrun", &["simctl", "list", "runtimes"]) {
        Ok(out) => out.contains("iOS"),
        Err(diag) => {
            // 不拒绝注册：simulatorRuntimeInstalled=false 只是让 manager 不派 simulator-build，
            // 这台机器的 preflight 仍可通过正规链路诊断。但必须响亮——静默 false 会让 runner
            // 在线却永远领不到 simulator-build 活，且无人知道为什么。
            tracing::warn!(error = %diag, "simctl list runtimes 失败，simulatorRuntimeInstalled 报 false——manager 将不派发 ios.simulator-build");
            false
        }
    }
}

#[cfg(target_os = "macos")]
fn metal_toolchain_installed() -> bool {
    match run_cmd_diag("xcrun", &["-f", "metal"]) {
        Ok(_) => true,
        Err(diag) => {
            tracing::warn!(error = %diag, "xcrun -f metal 失败，metalToolchainInstalled 报 false");
            false
        }
    }
}

#[cfg(target_os = "macos")]
fn ruby_fact() -> (bool, Option<String>) {
    match run_cmd_diag("ruby", &["--version"]) {
        Ok(out) => {
            let version = out
                .strip_prefix("ruby ")
                .and_then(|rest| rest.split_whitespace().next())
                .map(|v| v.split('p').next().unwrap_or(v).to_string());
            (true, version)
        }
        Err(diag) => {
            tracing::warn!(error = %diag, "ruby --version 失败，ruby.ready 报 false");
            (false, None)
        }
    }
}

#[cfg(target_os = "macos")]
fn cocoa_pods_fact() -> (bool, Option<String>) {
    match run_cmd_diag("pod", &["--version"]) {
        Ok(version) if !version.is_empty() => (true, Some(version)),
        Ok(_) => {
            tracing::warn!("pod --version 输出为空，cocoaPods.ready 报 false");
            (false, None)
        }
        Err(diag) => {
            tracing::warn!(error = %diag, "pod --version 失败，cocoaPods.ready 报 false");
            (false, None)
        }
    }
}

#[cfg(target_os = "macos")]
fn signing_fact() -> (bool, Option<String>) {
    // LaunchDaemon 没开 SessionCreate 时，find-identity 退出码仍是 0、输出 `0 valid identities`，
    // 不会走进这个 Err。硬失败（命令不存在等）才 warn——signing 只 gate 真机/归档，静默 false 不容易被察觉。
    let out = match run_cmd_diag("security", &["find-identity", "-v", "-p", "codesigning"]) {
        Ok(out) => out,
        Err(diag) => {
            tracing::warn!(error = %diag, "security find-identity 失败，signing.ready 报 false");
            return (false, None);
        }
    };
    // 每行形如 `  1) <40-hex> "name"`。必须按空白切 token，不能把整行 hex 字符拼起来——
    // 行号 `1)` 的 `1` 也是 hex，拼起来会得到 `1` + 指纹前 39 位，错一位且看起来仍像合法 SHA1。
    let fingerprint = parse_signing_fingerprint(&out);
    (fingerprint.is_some(), fingerprint)
}

/// 从 `security find-identity -v -p codesigning` 输出里取出第一个 40 位 hex token。
/// 不依赖 macOS：解析规则与采集命令分开测。
#[cfg(any(target_os = "macos", test))]
fn parse_signing_fingerprint(out: &str) -> Option<String> {
    out.lines().find_map(|line| {
        line.split_whitespace().find_map(|token| {
            (token.len() == 40 && token.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| token.to_ascii_uppercase())
        })
    })
}

/// 把 `NativeHeartbeatRequestFacts` 转成 runner 侧 `NativeRunnerSnapshot`（供 `adapt_native_job`
/// 的 epoch/factsHash/catalog/wrapper digest 漂移校验用）。
pub fn runner_snapshot(
    facts: &NativeHeartbeatRequestFacts,
    catalog: &NativeCatalog,
    epoch: u64,
) -> crate::exec::native_plan::NativeRunnerSnapshot {
    let mut wrapper_digests = std::collections::BTreeMap::new();
    for target in NativeTarget::all() {
        if let Some(digest) = catalog.digest_of(target) {
            wrapper_digests.insert(target, digest.to_string());
        }
    }
    crate::exec::native_plan::NativeRunnerSnapshot {
        epoch,
        facts_hash: facts.facts_hash.to_string(),
        target_catalog_revision: facts.native_target_catalog_revision.to_string(),
        wrapper_digests,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// 共享对拍向量来自 `fixtures/facts-hash-vector.json`（inputFacts + canonicalJson +
    /// expectedHash 三件套），manager 侧真实 `nativeFactsHash` 生成，TS/Rust 两端各自消费断言。
    /// Rust 侧必须复现同一 expectedHash **且 stable_json 产出与 canonicalJson 逐字节一致**，
    /// 否则真实心跳会被 manager 以 INVALID_BODY 拒收。
    fn shared_vector() -> (Value, String, String) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("facts-hash-vector.json");
        let value: Value = serde_json::from_str(&std::fs::read_to_string(path).expect("读共享 facts-hash 向量失败"))
            .expect("解析共享 facts-hash 向量失败");
        let input = value.get("inputFacts").expect("缺 inputFacts").clone();
        let canonical = value.get("canonicalJson").and_then(Value::as_str).expect("缺 canonicalJson").to_string();
        let expected = value.get("expectedHash").and_then(Value::as_str).expect("缺 expectedHash").to_string();
        (input, canonical, expected)
    }

    #[test]
    fn facts_hash_matches_shared_cross_language_vector() {
        let (input, canonical_json, expected_hash) = shared_vector();
        let hash = compute_facts_hash(&input).expect("计算共享向量 factsHash 失败");
        assert_eq!(hash, expected_hash, "Rust factsHash 与共享向量的 expectedHash 不一致——stableJson 或字段排除逻辑漂移");

        // 更强的断言：不仅 hash 对，canonical 中间产物也必须逐字节一致。只比 hash 的话，
        // "hash 恰好对但 canonicalJson 差一个不可见字符"这类错误会被掩盖。
        let obj = input.as_object().expect("inputFacts 必须是 object");
        let mut canonical: Map<String, Value> = Map::new();
        canonical.insert("domain".to_string(), Value::String("forge-native-facts-v1".to_string()));
        for (key, val) in obj {
            if key == "factsHash" || key == "observedAt" {
                continue;
            }
            if key == "wrapperDigests" {
                let mut arr = val.as_array().cloned().expect("wrapperDigests 必须是数组");
                arr.sort_by(|a, b| {
                    let ta = a.get("target").and_then(Value::as_str).unwrap_or("");
                    let tb = b.get("target").and_then(Value::as_str).unwrap_or("");
                    ta.cmp(tb)
                });
                canonical.insert(key.clone(), Value::Array(arr));
            } else {
                canonical.insert(key.clone(), val.clone());
            }
        }
        assert_eq!(stable_json(&Value::Object(canonical)), canonical_json, "stable_json 产出与共享 canonicalJson 不一致");
    }

    #[test]
    fn stable_json_sorts_keys_recursively_and_wrapper_digests_by_target() {
        // 反证 stable_json 真的在排序：两个只差 key 顺序的对象必须产出同一字符串。
        let a: Value = serde_json::from_str(r#"{"b":1,"a":{"d":4,"c":3}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":{"c":3,"d":4},"b":1}"#).unwrap();
        assert_eq!(stable_json(&a), stable_json(&b));
        assert_eq!(stable_json(&a), r#"{"a":{"c":3,"d":4},"b":1}"#);
    }

    #[test]
    fn parse_signing_fingerprint_does_not_swallow_the_index_digit() {
        // 真机 daemon 输出：行号 `1)` 的 `1` 是 hex。旧实现 filter 全行 hex 字符，
        // 会得到 1ED0995D6…EFAD346（缺末尾 F），看起来仍像合法 SHA1。
        let out = concat!(
            "  1) ED0995D6D8A2F7869C153BDEDF9B0453EFAD346F \"Apple Development: HOUYONG CHEN (G467C7W954)\"\n",
            "     1 valid identities found\n",
        );
        assert_eq!(
            parse_signing_fingerprint(out).as_deref(),
            Some("ED0995D6D8A2F7869C153BDEDF9B0453EFAD346F")
        );
        assert_eq!(parse_signing_fingerprint("     0 valid identities found\n"), None);
    }

    #[test]
    fn facts_hash_ignores_reported_hash_and_observed_at() {
        let (mut v, _, _) = shared_vector();
        let base = compute_facts_hash(&v).unwrap();
        // 改 factsHash / observedAt 不影响 canonical hash（它们被剔除）。
        v["factsHash"] = Value::String("sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_string());
        v["observedAt"] = Value::from(0u64);
        assert_eq!(compute_facts_hash(&v).unwrap(), base);
    }

    #[test]
    fn collect_produces_schema_valid_facts_on_macos() {
        // 只在 macOS 上采集；Linux CI 上跳过（main.rs 已 fail-closed 非 macOS）。
        if !cfg!(target_os = "macos") {
            eprintln!("跳过 collect_produces_schema_valid_facts_on_macos：非 macOS 主机不采集 native facts");
            return;
        }
        let dir = std::env::temp_dir().join(format!("forge-native-facts-collect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ios.preflight.sh"), "#!/bin/bash\necho preflight\n").unwrap();
        std::fs::write(dir.join("ios.simulator-build.sh"), "#!/bin/bash\necho sim\n").unwrap();
        let catalog = NativeCatalog::load(&dir).unwrap();
        let facts = collect(&catalog).expect("macOS 上采集 facts 应成功");
        // 重新算一遍必须等于自报 hash（manager 侧会做同样的事）。
        let value = serde_json::to_value(&facts).unwrap();
        assert_eq!(compute_facts_hash(&value).unwrap(), facts.facts_hash.to_string());
        assert_eq!(facts.executor_capability, "native-v1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
