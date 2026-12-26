//! Cryptographic derivation and verification primitives for LightLive-Next:
//! - Room key validation & random 80-bit key generation
//! - Argon2id (64 MiB) + HKDF-SHA256 roomId / room_auth_key derivation (zeroized on drop)
//! - HMAC-SHA256 DTLS fingerprint binding (`dtlsProof`) against signaling MITM
//! - RFC 8785 canonical JSON + Ed25519 update manifest verification

use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use ll_proto::{ErrorCode, LlError, UpdateManifest, MAX_ROOM_KEY_CHARS, MIN_ROOM_KEY_CHARS};
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

type HmacSha256 = Hmac<Sha256>;

const DOMAIN_SALT: &[u8] = b"LightLive-Next:v1:room-kdf";
const HKDF_INFO_ROOM_ID: &[u8] = b"ll-v1-room-id";
const HKDF_INFO_ROOM_AUTH: &[u8] = b"ll-v1-room-auth";
const KEY_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Derived room secrets. `room_auth_key` is zeroized automatically when dropped.
pub struct DerivedRoomKeys {
    pub room_id: String,
    pub room_auth_key: Zeroizing<[u8; 32]>,
}

/// Generates a 16-character random room key formatted as `XXXX-XXXX-XXXX-XXXX` (80-bit entropy).
pub fn generate_random_room_key() -> String {
    let mut raw = [0u8; 16];
    OsRng.fill_bytes(&mut raw);
    let mut out = String::with_capacity(19);
    for (idx, b) in raw.iter().enumerate() {
        if idx > 0 && idx % 4 == 0 {
            out.push('-');
        }
        out.push(KEY_ALPHABET[(b & 0x1F) as usize] as char);
    }
    raw.zeroize();
    out
}

/// Trims leading/trailing whitespace and validates room key length (`6..=128` UTF-8 chars).
pub fn validate_room_key(input: &str) -> Result<Zeroizing<String>, LlError> {
    let trimmed = input.trim();
    let count = trimmed.chars().count();
    if count < MIN_ROOM_KEY_CHARS {
        return Err(LlError::new(ErrorCode::KeyTooShort));
    }
    if count > MAX_ROOM_KEY_CHARS {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "房间密钥长度不能超过 128 位",
        ));
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

/// Derives `roomId` (43-char base64url) and `room_auth_key` (32 bytes, stays local)
/// using Argon2id (64 MiB, t=3, p=1) + HKDF-SHA256.
pub fn derive_room_keys(raw_key: &str) -> Result<DerivedRoomKeys, LlError> {
    let key = validate_room_key(raw_key)?;
    let params = Params::new(65_536, 3, 1, Some(32))
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("argon2 params: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);

    let mut master = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(key.as_bytes(), DOMAIN_SALT, &mut *master)
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("argon2 kdf: {e}")))?;

    let hk = Hkdf::<Sha256>::new(None, &*master);
    let mut room_id_bytes = [0u8; 32];
    hk.expand(HKDF_INFO_ROOM_ID, &mut room_id_bytes)
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("hkdf room_id: {e}")))?;

    let mut room_auth_key = Zeroizing::new([0u8; 32]);
    hk.expand(HKDF_INFO_ROOM_AUTH, &mut *room_auth_key)
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("hkdf room_auth: {e}")))?;

    let room_id = B64_URL.encode(room_id_bytes);
    room_id_bytes.zeroize();

    Ok(DerivedRoomKeys {
        room_id,
        room_auth_key,
    })
}

/// Computes `HMAC-SHA256(room_auth_key, roomId || "|" || peerId || "|" || dtlsFingerprint)`
/// encoded as lowercase hex.
pub fn compute_dtls_proof(
    room_auth_key: &[u8; 32],
    room_id: &str,
    peer_id: &str,
    dtls_fingerprint: &str,
) -> String {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(room_auth_key).expect("HMAC accepts any 32-byte key");
    mac.update(room_id.as_bytes());
    mac.update(b"|");
    mac.update(peer_id.as_bytes());
    mac.update(b"|");
    mac.update(dtls_fingerprint.trim().to_ascii_lowercase().as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time verification of peer `dtlsProof`.
pub fn verify_dtls_proof(
    room_auth_key: &[u8; 32],
    room_id: &str,
    peer_id: &str,
    dtls_fingerprint: &str,
    proof_hex: &str,
) -> Result<(), LlError> {
    let provided =
        hex::decode(proof_hex.trim()).map_err(|_| LlError::new(ErrorCode::PeerDtlsAuthFail))?;
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(room_auth_key).expect("HMAC accepts any 32-byte key");
    mac.update(room_id.as_bytes());
    mac.update(b"|");
    mac.update(peer_id.as_bytes());
    mac.update(b"|");
    mac.update(dtls_fingerprint.trim().to_ascii_lowercase().as_bytes());
    mac.verify_slice(&provided)
        .map_err(|_| LlError::new(ErrorCode::PeerDtlsAuthFail))
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn canonicalize_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted = Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for k in keys {
                sorted.insert(k.clone(), canonicalize_value(&map[k]));
            }
            Value::Object(sorted)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

/// Produces deterministic sorted-key canonical JSON bytes of `UpdateManifest`
/// with `signatureEd25519` stripped.
pub fn canonical_manifest_payload(manifest: &UpdateManifest) -> Result<Vec<u8>, LlError> {
    let mut val = serde_json::to_value(manifest)
        .map_err(|e| LlError::with_detail(ErrorCode::UpdateVerifyFail, e.to_string()))?;
    if let Value::Object(ref mut map) = val {
        map.remove("signatureEd25519");
    }
    let canonical = canonicalize_value(&val);
    serde_json::to_vec(&canonical)
        .map_err(|e| LlError::with_detail(ErrorCode::UpdateVerifyFail, e.to_string()))
}

pub fn sign_update_manifest(
    manifest: &mut UpdateManifest,
    signing_key: &SigningKey,
) -> Result<(), LlError> {
    let payload = canonical_manifest_payload(manifest)?;
    let sig = signing_key.sign(&payload);
    manifest.signature_ed25519 = Some(B64_STD.encode(sig.to_bytes()));
    Ok(())
}

pub fn verify_update_manifest(
    manifest: &UpdateManifest,
    verifying_key_bytes: &[u8; 32],
) -> Result<(), LlError> {
    let sig_b64 = manifest
        .signature_ed25519
        .as_deref()
        .ok_or_else(|| LlError::new(ErrorCode::UpdateVerifyFail))?;
    let sig_bytes = B64_STD
        .decode(sig_b64)
        .map_err(|_| LlError::new(ErrorCode::UpdateVerifyFail))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| LlError::new(ErrorCode::UpdateVerifyFail))?;
    let signature = Signature::from_bytes(&sig_arr);
    let vk = VerifyingKey::from_bytes(verifying_key_bytes)
        .map_err(|_| LlError::new(ErrorCode::UpdateVerifyFail))?;
    let payload = canonical_manifest_payload(manifest)?;
    vk.verify(&payload, &signature)
        .map_err(|_| LlError::new(ErrorCode::UpdateVerifyFail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{UpdateAsset, UpdateChannel};
    use std::collections::BTreeMap;

    #[test]
    fn random_key_format_and_uniqueness() {
        let k1 = generate_random_room_key();
        let k2 = generate_random_room_key();
        assert_eq!(k1.len(), 19);
        assert_eq!(k1.chars().filter(|&c| c == '-').count(), 3);
        assert_ne!(k1, k2);
        assert!(validate_room_key(&k1).is_ok());
    }

    #[test]
    fn room_key_validation_and_case_sensitivity() {
        assert_eq!(
            validate_room_key("  abc12  ").unwrap_err().code,
            ErrorCode::KeyTooShort
        );
        let a = derive_room_keys("RoomKey1").expect("derive A");
        let b = derive_room_keys("roomkey1").expect("derive B");
        let a2 = derive_room_keys("  RoomKey1  ").expect("derive A trimmed");
        assert_eq!(a.room_id.len(), 43);
        assert_eq!(a.room_id, a2.room_id);
        assert_eq!(*a.room_auth_key, *a2.room_auth_key);
        assert_ne!(a.room_id, b.room_id);
        assert_ne!(*a.room_auth_key, *b.room_auth_key);
    }

    #[test]
    fn dtls_proof_verify_and_reject_tamper() {
        let derived = derive_room_keys("SecretRoom99").expect("derive");
        let fp = "AA:BB:CC:DD:EE:FF:00:11";
        let proof = compute_dtls_proof(&derived.room_auth_key, &derived.room_id, "peerA", fp);
        assert!(verify_dtls_proof(
            &derived.room_auth_key,
            &derived.room_id,
            "peerA",
            &fp.to_lowercase(),
            &proof
        )
        .is_ok());
        assert_eq!(
            verify_dtls_proof(
                &derived.room_auth_key,
                &derived.room_id,
                "peerB",
                fp,
                &proof
            )
            .unwrap_err()
            .code,
            ErrorCode::PeerDtlsAuthFail
        );
    }

    #[test]
    fn release_script_full_manifest_matches_rust_canonical_signature() {
        // Checked-in fixture comes from the actual JS prepareArtifacts signer;
        // the deterministic seed is synthetic and never a production key.
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../scripts/release-signature.fixture.json"
        ))
        .unwrap();
        let vk: [u8; 32] = hex::decode(fixture["publicKeyHex"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let manifest: UpdateManifest = serde_json::from_value(fixture["manifest"].clone()).unwrap();
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.channel, UpdateChannel::Beta);
        assert_eq!(manifest.assets.len(), 2);
        verify_update_manifest(&manifest, &vk).expect("verify JS release manifest");

        // Reverse direction: sign the same full schema in Rust. Ed25519 is
        // deterministic, so the signature bytes must exactly match JS.
        let sk = SigningKey::from_bytes(&[42; 32]);
        assert_eq!(sk.verifying_key().to_bytes(), vk);
        let mut rust_signed = manifest.clone();
        rust_signed.signature_ed25519 = None;
        sign_update_manifest(&mut rust_signed, &sk).unwrap();
        assert_eq!(rust_signed, manifest);

        let mut tampered = manifest;
        tampered.assets.get_mut("windows-x64").unwrap().size_bytes += 1;
        assert_eq!(
            verify_update_manifest(&tampered, &vk).unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
    }

    #[test]
    fn ed25519_manifest_verify_and_reject_tamper() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();

        let mut assets = BTreeMap::new();
        assets.insert(
            "macos-aarch64".to_owned(),
            UpdateAsset {
                file_name: "LightLive-1.0.0-macOS-arm64.pkg".to_owned(),
                url: "https://updates.example.com/stable/1.0.0/pkg".to_owned(),
                size_bytes: 28_000_000,
                sha256: sha256_hex(b"installer-bytes"),
            },
        );
        let mut manifest = UpdateManifest {
            schema_version: 1,
            channel: UpdateChannel::Stable,
            version: "1.0.0".to_owned(),
            published_at_ms: 1_766_640_000_000,
            notes_md: "### 新增功能\n- 首个正式版".to_owned(),
            assets,
            signature_ed25519: None,
        };

        sign_update_manifest(&mut manifest, &sk).expect("sign");
        assert!(verify_update_manifest(&manifest, &vk).is_ok());

        // Tampering any field must fail verification
        let mut tampered = manifest.clone();
        tampered.version = "1.0.1".to_owned();
        assert_eq!(
            verify_update_manifest(&tampered, &vk).unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
    }
}
