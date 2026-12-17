//! client↔runner 的 Pods 内容缓存协商载荷。
//!
//! 这不是 manager 控制面 schema：workspace-init 直接发生在 client 与 runner 之间，
//! 因此把可选扩展包在现有生成 DTO 外，不改变 manager 的数据库或路由契约。旧 runner
//! 反序列化时会忽略未知的 `podsCache` 字段；新 runner 缺少该字段时仍按未请求处理。

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::generated::workspace_init_request::WorkspaceInitRequest;
use crate::generated::workspace_init_response::WorkspaceInitResponse;
use crate::plugin_runtime::PluginRuntimeWire;

/// client 在 workspace-init 前计算出的 Pods 内容身份。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodsCacheRequest {
    /// `Podfile.lock`（或无 Podfile.lock 时的 `Pods/Manifest.lock`）完整字节的 SHA-256。
    #[serde(rename = "podfileLockSha256")]
    pub podfile_lock_sha256: String,
    /// lock 文件中的 `PODFILE CHECKSUM:`，用于命中后对缓存做第二次身份核验。
    #[serde(rename = "podfileChecksum")]
    pub podfile_checksum: String,
    /// 相对于 workspace `src/` 的 Pods 目录，例如 `acme_iOS/Pods`。
    #[serde(rename = "podsPath")]
    pub pods_path: String,
}

impl PodsCacheRequest {
    /// 校验 wire 上所有会参与路径/缓存 key 的字段；真正的磁盘存在性由 runner 侧判断。
    pub fn is_well_formed(&self) -> bool {
        self.podfile_lock_sha256.len() == 64
            && self
                .podfile_lock_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            && !self.podfile_checksum.is_empty()
            && is_safe_relative_path(&self.pods_path)
            && Path::new(&self.pods_path)
                .file_name()
                .is_some_and(|name| name == "Pods")
    }
}

/// 在旧 `WorkspaceInitRequest` 外增加可选 Pods 缓存协商与插件虚拟化运行时字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceInitRequestWire {
    #[serde(flatten)]
    pub base: WorkspaceInitRequest,
    #[serde(rename = "podsCache", default, skip_serializing_if = "Option::is_none")]
    pub pods_cache: Option<PodsCacheRequest>,
    #[serde(rename = "pluginRuntime", default, skip_serializing_if = "Option::is_none")]
    pub plugin_runtime: Option<PluginRuntimeWire>,
}

/// runner 对本次协商的结果。`None` 表示旧 runner 或本次没有请求缓存；`hit=false`
/// 不能被 client 当成错误，只表示接下来仍需传 Pods。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodsCacheResponse {
    pub hit: bool,
}

/// 在旧 `WorkspaceInitResponse` 外增加可选命中结果与 CAS / 插件 shim 能力宣告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceInitResponseWire {
    #[serde(flatten)]
    pub base: WorkspaceInitResponse,
    #[serde(rename = "podsCache", default, skip_serializing_if = "Option::is_none")]
    pub pods_cache: Option<PodsCacheResponse>,
    #[serde(rename = "casSyncSupported", default, skip_serializing_if = "Option::is_none")]
    pub cas_sync_supported: Option<bool>,
    #[serde(rename = "pluginShimsSupported", default, skip_serializing_if = "Option::is_none")]
    pub plugin_shims_supported: Option<bool>,
}

/// 跨平台的相对路径守卫：绝对路径、`.`/`..` 分量和 Windows 分隔符均拒绝。
pub fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && !Path::new(path).is_absolute()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> PodsCacheRequest {
        PodsCacheRequest {
            podfile_lock_sha256: "a".repeat(64),
            podfile_checksum: "b".repeat(40),
            pods_path: "acme_iOS/Pods".to_string(),
        }
    }

    #[test]
    fn pods_cache_request_round_trips_camel_case_wire_fields() {
        let raw = serde_json::to_value(request()).unwrap();
        assert_eq!(raw["podfileLockSha256"], "a".repeat(64));
        assert_eq!(raw["podfileChecksum"], "b".repeat(40));
        assert_eq!(raw["podsPath"], "acme_iOS/Pods");
        assert_eq!(
            serde_json::from_value::<PodsCacheRequest>(raw).unwrap(),
            request()
        );
    }

    #[test]
    fn pods_cache_request_rejects_bad_key_and_path() {
        let mut bad = request();
        bad.podfile_lock_sha256 = "x".repeat(64);
        assert!(!bad.is_well_formed());
        bad = request();
        bad.pods_path = "../Pods".to_string();
        assert!(!bad.is_well_formed());
        bad = request();
        bad.pods_path = "C:\\Pods".to_string();
        assert!(!bad.is_well_formed());
        bad = request();
        bad.pods_path = "acme_iOS/build".to_string();
        assert!(!bad.is_well_formed());
        bad = request();
        bad.pods_path = "acme_iOS/foo".to_string();
        assert!(!bad.is_well_formed());
    }

    #[test]
    fn workspace_init_wire_keeps_legacy_shape_when_cache_is_not_requested() {
        let base = serde_json::from_value::<WorkspaceInitRequest>(serde_json::json!({
            "syncRules": {"exclude": [".git"]},
            "syncRulesHash": "sha256:test"
        }))
        .unwrap();
        let wire = WorkspaceInitRequestWire {
            base,
            pods_cache: None,
            plugin_runtime: None,
        };
        let raw = serde_json::to_value(wire).unwrap();
        assert!(raw.get("podsCache").is_none());
        assert!(raw.get("pluginRuntime").is_none());
        assert_eq!(raw["syncRulesHash"], "sha256:test");
    }

    #[test]
    fn workspace_init_response_wire_is_backward_compatible_with_legacy_peers() {
        let resp = WorkspaceInitResponseWire {
            base: WorkspaceInitResponse {
                sync_rules_hash: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .parse()
                    .unwrap(),
                manifest_version: 2,
                rebuilt: false,
            },
            pods_cache: None,
            cas_sync_supported: Some(true),
            plugin_shims_supported: Some(true),
        };
        let raw = serde_json::to_value(&resp).unwrap();
        assert_eq!(raw["casSyncSupported"], true);
        assert_eq!(raw["pluginShimsSupported"], true);
        // 旧客户端直接按 WorkspaceInitResponse 解析不会报错
        let legacy: WorkspaceInitResponse = serde_json::from_value(raw).unwrap();
        assert_eq!(legacy.manifest_version, 2);

        // 新客户端解析旧 Runner 不带扩展字段的响应得到 None
        let old_raw = serde_json::json!({
            "syncRulesHash": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "manifestVersion": 5,
            "rebuilt": true
        });
        let parsed_new: WorkspaceInitResponseWire = serde_json::from_value(old_raw).unwrap();
        assert_eq!(parsed_new.cas_sync_supported, None);
        assert_eq!(parsed_new.plugin_shims_supported, None);
    }
}
