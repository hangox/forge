//! Forge 数据面的两个签名域 + capability token 解包（13-01 §五/§六）。
//!
//! 手写模块（同 `relay_protocol.rs`/`data_plane.rs`），只做**字节构造与解码**，不做 Ed25519
//! sign/verify——那属于 T12（runner Endpoint key）/T08（manager capability key），落在 runner/
//! manager 侧，不在 forge-proto。这里暴露的 `endpoint_binding_message`/`signing_input` 是两侧
//! 都要用到的「签名输入字节串」构造，是跨语言签名的唯一真相源。
//!
//! 两个签名域：
//! - Endpoint 绑定：`forge:endpoint-binding:v1\0` + entityKind + \0 + entityId + \0 + challengeId + \0 + nonce(32B)
//! - Capability：`forge:capability:v1\0` + payload 的 base64url 段（**不是解码后的 JSON**，避免 TS/Rust key 排序不一致）

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

/// Endpoint 绑定签名的域前缀（13-01 §5.1）。
pub const ENDPOINT_BINDING_DOMAIN: &[u8] = b"forge:endpoint-binding:v1\0";

/// Capability token 的前缀（13-01 §6.1）。
pub const CAPABILITY_PREFIX: &str = "fgc1";

/// Capability 签名的域前缀（13-01 §6.1：签名输入是 `forge:capability:v1\0` + payload-base64url）。
pub const CAPABILITY_DOMAIN: &[u8] = b"forge:capability:v1\0";

/// Capability payload 的 base64url 段解码后的字节数上限（13-01 §6.3）。
pub const CAPABILITY_MAX_PAYLOAD_BYTES: usize = 16 * 1024;

/// 构造 Endpoint 绑定签名消息字节（13-01 §5.1）。`entity_kind` 只能是 `device` 或 `runner`
/// （由调用方保证，这里只做字节拼接）。
pub fn endpoint_binding_message(
    entity_kind: &str,
    entity_id: &str,
    challenge_id: &str,
    nonce: &[u8; 32],
) -> Vec<u8> {
    let mut out = ENDPOINT_BINDING_DOMAIN.to_vec();
    out.extend_from_slice(entity_kind.as_bytes());
    out.push(0);
    out.extend_from_slice(entity_id.as_bytes());
    out.push(0);
    out.extend_from_slice(challenge_id.as_bytes());
    out.push(0);
    out.extend_from_slice(nonce);
    out
}

/// 解包后的 capability token：payload 的 base64url 段、解码后的 payload 字节、64 字节签名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedCapability {
    pub payload_segment: String,
    pub payload_bytes: Vec<u8>,
    pub signature: [u8; 64],
}

#[derive(Debug, thiserror::Error)]
pub enum CapabilityDecodeError {
    #[error("capability token 段数不对：期望 3 段，实际 {0} 段")]
    WrongSegmentCount(usize),
    #[error("capability token 前缀不对：期望 {CAPABILITY_PREFIX}")]
    BadPrefix,
    #[error("payload 不是合法 base64url: {0}")]
    BadPayloadBase64(base64::DecodeError),
    #[error("payload 解码后 {0} 字节，超过上限 {CAPABILITY_MAX_PAYLOAD_BYTES}")]
    PayloadTooLarge(usize),
    #[error("signature 不是合法 base64url: {0}")]
    BadSignatureBase64(base64::DecodeError),
    #[error("signature 长度不对：期望 64 字节，实际 {0} 字节")]
    BadSignatureLength(usize),
}

/// 解包 `fgc1.<payload-base64url>.<signature-base64url>`（13-01 §6.3）。只做格式/长度校验，
/// **不校验时间/Endpoint/operation**——那是 runner verifier（T13）的职责。
pub fn decode_capability(token: &str) -> Result<EncodedCapability, CapabilityDecodeError> {
    let segments: Vec<&str> = token.split('.').collect();
    if segments.len() != 3 {
        return Err(CapabilityDecodeError::WrongSegmentCount(segments.len()));
    }
    if segments[0] != CAPABILITY_PREFIX {
        return Err(CapabilityDecodeError::BadPrefix);
    }
    let payload_segment = segments[1];
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_segment)
        .map_err(CapabilityDecodeError::BadPayloadBase64)?;
    if payload_bytes.len() > CAPABILITY_MAX_PAYLOAD_BYTES {
        return Err(CapabilityDecodeError::PayloadTooLarge(payload_bytes.len()));
    }
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(segments[2])
        .map_err(CapabilityDecodeError::BadSignatureBase64)?;
    let signature: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|v: Vec<u8>| CapabilityDecodeError::BadSignatureLength(v.len()))?;
    Ok(EncodedCapability {
        payload_segment: payload_segment.to_string(),
        payload_bytes,
        signature,
    })
}

/// 构造 capability 签名的输入字节串：`CAPABILITY_DOMAIN` + payload 的 base64url 段（13-01 §6.1）。
/// 接收方用 payload_segment 原样构造，不重新序列化 JSON。
pub fn signing_input(payload_segment: &str) -> Vec<u8> {
    let mut out = CAPABILITY_DOMAIN.to_vec();
    out.extend_from_slice(payload_segment.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
    use std::path::PathBuf;

    fn crypto_fixture(name: &str) -> serde_json::Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("crypto")
            .join(name);
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读 {} 失败: {e}", path.display()));
        serde_json::from_str(&raw).unwrap()
    }

    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }
    fn hex_encode(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn endpoint_binding_message_字节构造正确() {
        let fixture = crypto_fixture("endpoint-proof.json");
        let nonce: [u8; 32] = hex_to_bytes(fixture["nonceHex"].as_str().unwrap()).try_into().unwrap();
        let msg = endpoint_binding_message(
            fixture["entityKind"].as_str().unwrap(),
            fixture["entityId"].as_str().unwrap(),
            fixture["challengeId"].as_str().unwrap(),
            &nonce,
        );
        assert_eq!(hex_encode(&msg), fixture["messageHex"].as_str().unwrap());
    }

    #[test]
    fn endpoint_proof_rust_重新签_与fixture签名一致() {
        // 反证：撤销 endpoint_binding_message 的字节拼接（或换密钥），这里就会与 fixture 签名不一致。
        let fixture = crypto_fixture("endpoint-proof.json");
        let secret: [u8; 32] = hex_to_bytes(fixture["secretKeyHex"].as_str().unwrap()).try_into().unwrap();
        let nonce: [u8; 32] = hex_to_bytes(fixture["nonceHex"].as_str().unwrap()).try_into().unwrap();
        let msg = endpoint_binding_message(
            fixture["entityKind"].as_str().unwrap(),
            fixture["entityId"].as_str().unwrap(),
            fixture["challengeId"].as_str().unwrap(),
            &nonce,
        );
        let signing_key = SigningKey::from_bytes(&secret);
        let sig = signing_key.sign(&msg).to_bytes();
        // 用 ed25519 验签确认签名对 fixture 的公钥（endpointId）有效，且与 fixture 的 signature 一致。
        let fixture_sig = base64_url_decode(fixture["signatureB64"].as_str().unwrap());
        assert_eq!(sig.to_vec(), fixture_sig, "Rust 重签结果必须与 fixture 签名逐字节一致");
    }

    #[test]
    fn endpoint_proof_签名对endpoint_id有效() {
        let fixture = crypto_fixture("endpoint-proof.json");
        let public: [u8; 32] = hex_to_bytes(fixture["endpointId"].as_str().unwrap()).try_into().unwrap();
        let msg = hex_to_bytes(fixture["messageHex"].as_str().unwrap());
        let sig = base64_url_decode(fixture["signatureB64"].as_str().unwrap());
        let verifying_key = VerifyingKey::from_bytes(&public).unwrap();
        let signature = Signature::from_bytes(&sig.try_into().unwrap());
        verifying_key.verify(&msg, &signature).expect("fixture 签名应对 endpointId 有效");
    }

    #[test]
    fn decode_capability_解包token() {
        let fixture = crypto_fixture("capability-token.json");
        let token = fixture["token"].as_str().unwrap();
        let decoded = decode_capability(token).unwrap();
        // payload_segment 就是 token 的中间段，base64url 原样保留——**不重新序列化 JSON**（这正是
        // 13-01 §6.1 的动机：签 base64url 段而非解码后的 JSON，避免 TS/Rust key 排序不一致）。
        assert_eq!(decoded.payload_segment, token.split('.').nth(1).unwrap());
        // payload_bytes 解码后能解析回与 fixture 语义一致的 JSON（serde_json::Value 比较忽略 key 顺序）。
        let parsed: serde_json::Value = serde_json::from_slice(&decoded.payload_bytes).unwrap();
        assert_eq!(parsed, fixture["payload"]);
        assert_eq!(decoded.signature.len(), 64);
    }

    #[test]
    fn capability_token_rust_验签_通过() {
        let fixture = crypto_fixture("capability-token.json");
        let token = fixture["token"].as_str().unwrap();
        let public: [u8; 32] = hex_to_bytes(fixture["publicKeyHex"].as_str().unwrap()).try_into().unwrap();
        let decoded = decode_capability(token).unwrap();
        let message = signing_input(&decoded.payload_segment);
        let verifying_key = VerifyingKey::from_bytes(&public).unwrap();
        let signature = Signature::from_bytes(&decoded.signature);
        verifying_key.verify(&message, &signature).expect("Node 签发的 token 应被 Rust 验签通过");
    }

    #[test]
    fn capability_token_改payload_验签失败() {
        // 反证：把 payload 段改一个字节，验签必须失败。
        let fixture = crypto_fixture("capability-token.json");
        let token = fixture["token"].as_str().unwrap();
        let decoded = decode_capability(token).unwrap();
        let mut tampered_segment = decoded.payload_segment.clone();
        // 改 payload 段的第一个字符（base64url 合法字符范围内翻一个）。
        let first = tampered_segment.chars().next().unwrap();
        let replacement = if first == 'A' { 'B' } else { 'A' };
        tampered_segment.replace_range(..1, &replacement.to_string());
        let message = signing_input(&tampered_segment);
        let public: [u8; 32] = hex_to_bytes(fixture["publicKeyHex"].as_str().unwrap()).try_into().unwrap();
        let verifying_key = VerifyingKey::from_bytes(&public).unwrap();
        let signature = Signature::from_bytes(&decoded.signature);
        assert!(verifying_key.verify(&message, &signature).is_err(), "改 payload 后验签必须失败");
    }

    #[test]
    fn capability_token_改signature_验签失败() {
        // 反证：把签名改一个字节，验签必须失败。
        let fixture = crypto_fixture("capability-token.json");
        let token = fixture["token"].as_str().unwrap();
        let decoded = decode_capability(token).unwrap();
        let message = signing_input(&decoded.payload_segment);
        let public: [u8; 32] = hex_to_bytes(fixture["publicKeyHex"].as_str().unwrap()).try_into().unwrap();
        let verifying_key = VerifyingKey::from_bytes(&public).unwrap();
        let mut sig = decoded.signature;
        sig[0] ^= 0x01;
        let signature = Signature::from_bytes(&sig);
        assert!(verifying_key.verify(&message, &signature).is_err(), "改 signature 后验签必须失败");
    }

    #[test]
    fn decode_capability_非法token_报错() {
        assert!(matches!(decode_capability("fgc1.abc"), Err(CapabilityDecodeError::WrongSegmentCount(2))));
        assert!(matches!(decode_capability("bad.abc.def"), Err(CapabilityDecodeError::BadPrefix)));
        assert!(matches!(
            decode_capability("fgc1.@@@.AA"),
            Err(CapabilityDecodeError::BadPayloadBase64(_))
        ));
        // signature 长度不是 64 字节（"AA" 解码是 1 字节）
        assert!(matches!(
            decode_capability("fgc1.eyJhIjoxfQ.AA"),
            Err(CapabilityDecodeError::BadSignatureLength(1))
        ));
    }

    // 测试内联的 base64url 编解码 helper（不引入额外依赖，仅测试用）。
    fn base64_url_decode(s: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(s).unwrap()
    }
}
