//! 单文件 `SHA-256` CAS 同步的数据面 Additive Wire 契约（docs/design/47 §2.3）。
//!
//! 复用 `SyncChangeset` 的 `ChangesetMeta` / `ChangesetResponse` 外层包装：
//!   - 不新增 `DataOperation` 变体，零 `CONTROL_PROTOCOL_DIGEST` 变更；
//!   - HTTP multipart 与 Iroh stream framing 同构承载；
//!   - 旧端无 `casOp` 时 `cas_op` 反序列化为 `None`，原样走既有 `changeset` 路径。

use serde::{Deserialize, Serialize};

use crate::generated::changeset_meta::ChangesetMeta;
use crate::generated::changeset_response::ChangesetResponse;

/// 校验字符串是否为合法的 64 位小写 ASCII 十六进制 `SHA-256` 摘要。
pub fn is_valid_lowercase_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CasWireEncoding {
    Identity,
    Zstd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CasBlobItem {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum CasChangesetOp {
    /// 对账并物化完整工作区目标树：目标树全部条目复用 `ChangesetMeta.upserts` 承载，`deletes` 为空，
    /// 二进制流 payload 为 0 字节。
    Reconcile,
    /// 分批流式上传缺失的 CAS 文件对象：二进制流为（zstd 或未压缩的）tar 流，
    /// tar entry 路径即为其 64 位小写 hex `sha256`，顺序与 `blobs` 列表一致。
    UploadBlobs {
        blobs: Vec<CasBlobItem>,
        encoding: CasWireEncoding,
    },
}

/// 在 `ChangesetMeta` 外包裹可选 `casOp` 字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesetMetaWire {
    #[serde(flatten)]
    pub base: ChangesetMeta,
    #[serde(rename = "casOp", default, skip_serializing_if = "Option::is_none")]
    pub cas_op: Option<CasChangesetOp>,
}

/// 在 `ChangesetResponse` 外包裹可选 `missingBlobs` 与 `appliedFiles` 字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesetResponseWire {
    #[serde(flatten)]
    pub base: ChangesetResponse,
    #[serde(rename = "missingBlobs", default, skip_serializing_if = "Vec::is_empty")]
    pub missing_blobs: Vec<String>,
    #[serde(rename = "appliedFiles", default, skip_serializing_if = "Option::is_none")]
    pub applied_files: Option<u64>,
}

impl From<ChangesetResponse> for ChangesetResponseWire {
    fn from(base: ChangesetResponse) -> Self {
        Self {
            base,
            missing_blobs: Vec::new(),
            applied_files: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_validator_only_accepts_64_lowercase_hex() {
        assert!(is_valid_lowercase_sha256(&"0123456789abcdef".repeat(4)));
        assert!(!is_valid_lowercase_sha256(&"0123456789ABCDEF".repeat(4)));
        assert!(!is_valid_lowercase_sha256("abcd"));
        assert!(!is_valid_lowercase_sha256(&format!("../../{}", "a".repeat(58))));
    }

    #[test]
    fn legacy_changeset_meta_and_response_remain_wire_identical() {
        let legacy_json = serde_json::json!({
            "baseVersion": 3,
            "upserts": [],
            "deletes": ["old.txt"]
        });
        let wire: ChangesetMetaWire = serde_json::from_value(legacy_json.clone()).unwrap();
        assert!(wire.cas_op.is_none());
        assert_eq!(wire.base.base_version, 3);
        assert_eq!(serde_json::to_value(&wire).unwrap(), legacy_json);

        let resp_wire = ChangesetResponseWire::from(ChangesetResponse { manifest_version: 4 });
        assert_eq!(
            serde_json::to_value(&resp_wire).unwrap(),
            serde_json::json!({ "manifestVersion": 4 })
        );
    }

    #[test]
    fn cas_reconcile_and_upload_blobs_round_trip() {
        let base: ChangesetMeta = serde_json::from_value(serde_json::json!({
            "baseVersion": 1,
            "upserts": [],
            "deletes": []
        }))
        .unwrap();
        let rec_wire = ChangesetMetaWire {
            base: base.clone(),
            cas_op: Some(CasChangesetOp::Reconcile),
        };
        let rec_val = serde_json::to_value(&rec_wire).unwrap();
        assert_eq!(rec_val["casOp"], serde_json::json!({ "op": "reconcile" }));
        let rec_parsed: ChangesetMetaWire = serde_json::from_value(rec_val).unwrap();
        assert_eq!(rec_parsed.cas_op, Some(CasChangesetOp::Reconcile));

        let sha = "a".repeat(64);
        let up_wire = ChangesetMetaWire {
            base,
            cas_op: Some(CasChangesetOp::UploadBlobs {
                blobs: vec![CasBlobItem {
                    sha256: sha.clone(),
                    size: 1024,
                }],
                encoding: CasWireEncoding::Zstd,
            }),
        };
        let up_val = serde_json::to_value(&up_wire).unwrap();
        assert_eq!(up_val["casOp"]["op"], "uploadBlobs");
        assert_eq!(up_val["casOp"]["encoding"], "zstd");
        assert_eq!(up_val["casOp"]["blobs"][0]["sha256"], sha);

        let resp_wire = ChangesetResponseWire {
            base: ChangesetResponse { manifest_version: 1 },
            missing_blobs: vec![sha.clone()],
            applied_files: Some(0),
        };
        let resp_val = serde_json::to_value(&resp_wire).unwrap();
        assert_eq!(resp_val["missingBlobs"], serde_json::json!([sha]));
        assert_eq!(resp_val["appliedFiles"], 0);
        // 旧客户端按 ChangesetResponse 反序列化时自动忽略新增字段
        let legacy_resp: ChangesetResponse = serde_json::from_value(resp_val).unwrap();
        assert_eq!(legacy_resp.manifest_version, 1);
    }
}
