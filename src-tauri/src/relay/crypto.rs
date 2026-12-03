use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::Sha256;

use crate::error::{AppError, AppResult};

pub const CODE_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
pub const CODE_LENGTH: usize = 16;
const EDIT_SALT: &[u8] = b"echostream-edit-v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SealedBlob {
    pub iv: String,
    pub ciphertext: String,
}

#[derive(Debug, Clone)]
pub struct PairingKeys {
    pub pairing_id: String,
    pub key_b64u: String,
}

pub fn random_b64u(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

pub fn new_pairing() -> PairingKeys {
    PairingKeys {
        pairing_id: random_b64u(16),
        key_b64u: random_b64u(32),
    }
}

pub fn encrypt_v1<T: Serialize>(key_b64u: &str, aad_id: &str, value: &T) -> AppResult<SealedBlob> {
    let key_bytes = URL_SAFE_NO_PAD
        .decode(key_b64u)
        .map_err(|e| AppError::Relay(format!("Invalid key: {e}")))?;
    if key_bytes.len() != 32 {
        return Err(AppError::Relay("Key must be 32 bytes".into()));
    }
    let cipher = Aes256Gcm::new_from_slice(&key_bytes)
        .map_err(|e| AppError::Relay(format!("Cipher init: {e}")))?;
    let mut iv_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv_bytes);
    let plaintext = serde_json::to_vec(value)?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&iv_bytes),
            Payload {
                msg: &plaintext,
                aad: aad_id.as_bytes(),
            },
        )
        .map_err(|e| AppError::Relay(format!("Encrypt failed: {e}")))?;

    Ok(SealedBlob {
        iv: URL_SAFE_NO_PAD.encode(iv_bytes),
        ciphertext: URL_SAFE_NO_PAD.encode(ct),
    })
}

pub fn decrypt_v1<T: DeserializeOwned>(
    key_b64u: &str,
    aad_id: &str,
    blob: &SealedBlob,
) -> AppResult<T> {
    let key_bytes = URL_SAFE_NO_PAD
        .decode(key_b64u)
        .map_err(|e| AppError::Relay(format!("Invalid key: {e}")))?;
    if key_bytes.len() != 32 {
        return Err(AppError::Relay("Key must be 32 bytes".into()));
    }
    let iv_bytes = URL_SAFE_NO_PAD
        .decode(&blob.iv)
        .map_err(|e| AppError::Relay(format!("Invalid IV: {e}")))?;
    if iv_bytes.len() != 12 {
        return Err(AppError::Relay("IV must be 12 bytes".into()));
    }
    let ct_bytes = URL_SAFE_NO_PAD
        .decode(&blob.ciphertext)
        .map_err(|e| AppError::Relay(format!("Invalid ciphertext: {e}")))?;

    let cipher = Aes256Gcm::new_from_slice(&key_bytes)
        .map_err(|e| AppError::Relay(format!("Cipher init: {e}")))?;
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&iv_bytes),
            Payload {
                msg: &ct_bytes,
                aad: aad_id.as_bytes(),
            },
        )
        .map_err(|_| AppError::Relay("Decryption / authentication failed".into()))?;

    Ok(serde_json::from_slice(&plaintext)?)
}

pub fn new_edit_code() -> String {
    let mut bytes = [0u8; CODE_LENGTH];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|b| CODE_ALPHABET[(b & 31) as usize] as char)
        .collect()
}

pub fn normalize_edit_code(typed: &str) -> String {
    let mut cleaned = String::with_capacity(CODE_LENGTH);
    for ch in typed.chars() {
        if ch.is_whitespace() || ch == '-' {
            continue;
        }
        let up = ch.to_ascii_uppercase();
        let mapped = match up {
            'O' => '0',
            'I' | 'L' => '1',
            _ => up,
        };
        if !CODE_ALPHABET.contains(&(mapped as u8)) {
            return String::new();
        }
        cleaned.push(mapped);
    }
    if cleaned.len() == CODE_LENGTH {
        cleaned
    } else {
        String::new()
    }
}

pub fn format_edit_code(code: &str) -> String {
    code.as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("-")
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC key");
    mac.update(data);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

pub fn derive_edit_session(code: &str) -> (String, String) {
    let prk = hmac_sha256(EDIT_SALT, code.as_bytes());
    let mut sid_info = Vec::from(b"session-id".as_slice());
    sid_info.push(1);
    let sid_full = hmac_sha256(&prk, &sid_info);
    let session_id = URL_SAFE_NO_PAD.encode(&sid_full[..16]);

    let mut key_info = Vec::from(b"key".as_slice());
    key_info.push(1);
    let key_full = hmac_sha256(&prk, &key_info);
    let key = URL_SAFE_NO_PAD.encode(key_full);
    (session_id, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct TestChangesEnvelope {
        v: u32,
        kind: String,
        data: serde_json::Value,
    }

    #[test]
    fn edit_session_spec_vectors() {
        assert_eq!(
            derive_edit_session("0000000000000000"),
            (
                "PdBTeJv--JdaQ_jQSCQ69w".into(),
                "BTL1y2pyJAcd3nms-Pp4D6Cfq6wHLYSdw_8VqtT0aFE".into()
            )
        );
        assert_eq!(
            derive_edit_session("7KQ4M2XP9HDT3WNA"),
            (
                "dq1sJBQZ0G-AeEKV23To-w".into(),
                "GBdzadxqeDkxGh9cGITr4GwuzESmOJC0XOcaygAqTGA".into()
            )
        );
        assert_eq!(
            derive_edit_session("ZZZZZZZZZZZZZZZZ"),
            (
                "A09rZ389lWhwjOgAFpOS8A".into(),
                "AFdbh92ois5cXfItlPd54eepsttIA6oDUog67yEan2A".into()
            )
        );

        assert_eq!(normalize_edit_code("7kq4-m2xp 9hdt-3wna"), "7KQ4M2XP9HDT3WNA");
        assert_eq!(normalize_edit_code("o1l1-0000-0000-0000"), "0111000000000000");
        assert_eq!(normalize_edit_code("7KQ4-M2XP-9HDT-3WN"), "");
        assert_eq!(normalize_edit_code("7KQ4-M2XP-9HDT-3WNU"), "");

        // Sealed vector from specs/edit_session.json
        let (sid, key) = derive_edit_session("7KQ4M2XP9HDT3WNA");
        let blob = SealedBlob {
            iv: "UDHQ5b2yjFo1V4A2".into(),
            ciphertext: "-Op-tdawPvnEH0nH8yOXvg4bQPIVciER2aWfBBUFhZw-O5zAwwj09eCFsa1z89ysso6YpYiL0t-3wPumN-pPrKLKeEsEITCKXZJr5P63HXZ9GwJ0rlcD3Vi8EIns2VPywtJascbINgaWTe5DIh80DG2PCbw".into(),
        };
        let opened: TestChangesEnvelope = decrypt_v1(&key, &sid, &blob).unwrap();
        assert_eq!(opened.v, 1);
        assert_eq!(opened.kind, "changes");
        assert_eq!(opened.data["base"], 2);
        assert_eq!(opened.data["ops"][0]["name"], "CNN News");
    }
}
