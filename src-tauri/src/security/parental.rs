use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::Hmac;
use pbkdf2::pbkdf2;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::error::{AppError, AppResult};
use crate::security::vault;

const PIN_VAULT_KEY: &str = "parental_pin";
pub const PIN_LENGTH: usize = 6;
pub const MAX_TRIES: u32 = 5;
pub const LOCKOUT_SECONDS: i64 = 300;
const PBKDF2_ROUNDS: u32 = 120_000;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PinRecord {
    salt_b64: String,
    hash_b64: String,
    failed_tries: u32,
    locked_until_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParentalStatus {
    pub is_set: bool,
    pub failed_tries: u32,
    pub max_tries: u32,
    pub locked_until_epoch: i64,
    pub remaining_lockout_sec: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinVerifyResult {
    pub ok: bool,
    pub locked_out: bool,
    pub remaining_lockout_sec: i64,
    pub remaining_tries: u32,
}

pub fn is_valid_new_pin(pin: &str) -> bool {
    pin.len() == PIN_LENGTH && pin.bytes().all(|b| b.is_ascii_digit())
}

fn hash_pin(pin: &str, salt: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::<Hmac<Sha256>>(pin.as_bytes(), salt, PBKDF2_ROUNDS, &mut out)
        .expect("HMAC-SHA256 PBKDF2");
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn load_record() -> AppResult<Option<PinRecord>> {
    match vault::load_secret(PIN_VAULT_KEY)? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

fn save_record(rec: &PinRecord) -> AppResult<()> {
    let bytes = serde_json::to_vec(rec)?;
    vault::store_secret(PIN_VAULT_KEY, &bytes)
}

pub fn get_status(now_epoch: i64) -> AppResult<ParentalStatus> {
    match load_record()? {
        None => Ok(ParentalStatus {
            is_set: false,
            failed_tries: 0,
            max_tries: MAX_TRIES,
            locked_until_epoch: 0,
            remaining_lockout_sec: 0,
        }),
        Some(rec) => {
            let rem = (rec.locked_until_epoch - now_epoch).max(0);
            Ok(ParentalStatus {
                is_set: true,
                failed_tries: if rem == 0 && rec.failed_tries >= MAX_TRIES {
                    0
                } else {
                    rec.failed_tries
                },
                max_tries: MAX_TRIES,
                locked_until_epoch: rec.locked_until_epoch,
                remaining_lockout_sec: rem,
            })
        }
    }
}

pub fn set_pin(new_pin: &str, current_pin: Option<&str>, now_epoch: i64) -> AppResult<()> {
    if !is_valid_new_pin(new_pin) {
        return Err(AppError::Invalid(
            "Parental PIN must be exactly 6 digits (0-9).".into(),
        ));
    }
    if let Some(existing) = load_record()? {
        if existing.locked_until_epoch > now_epoch {
            return Err(AppError::Security(
                "PIN entry is temporarily locked due to too many failed attempts.".into(),
            ));
        }
        let cur = current_pin.unwrap_or("");
        let res = verify_pin(cur, now_epoch)?;
        if !res.ok {
            return Err(AppError::Security("Current PIN is incorrect.".into()));
        }
    }
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let digest = hash_pin(new_pin, &salt);
    let rec = PinRecord {
        salt_b64: STANDARD.encode(salt),
        hash_b64: STANDARD.encode(digest),
        failed_tries: 0,
        locked_until_epoch: 0,
    };
    save_record(&rec)
}

pub fn clear_pin(current_pin: &str, now_epoch: i64) -> AppResult<()> {
    let res = verify_pin(current_pin, now_epoch)?;
    if !res.ok {
        return Err(AppError::Security("Current PIN is incorrect.".into()));
    }
    vault::delete_secret(PIN_VAULT_KEY)
}

pub fn verify_pin(pin: &str, now_epoch: i64) -> AppResult<PinVerifyResult> {
    let Some(mut rec) = load_record()? else {
        return Ok(PinVerifyResult {
            ok: true,
            locked_out: false,
            remaining_lockout_sec: 0,
            remaining_tries: MAX_TRIES,
        });
    };

    if rec.locked_until_epoch > now_epoch {
        return Ok(PinVerifyResult {
            ok: false,
            locked_out: true,
            remaining_lockout_sec: rec.locked_until_epoch - now_epoch,
            remaining_tries: 0,
        });
    }

    if rec.locked_until_epoch > 0 && rec.locked_until_epoch <= now_epoch {
        rec.failed_tries = 0;
        rec.locked_until_epoch = 0;
    }

    let salt = STANDARD
        .decode(&rec.salt_b64)
        .map_err(|e| AppError::Security(e.to_string()))?;
    let expected = STANDARD
        .decode(&rec.hash_b64)
        .map_err(|e| AppError::Security(e.to_string()))?;
    let actual = hash_pin(pin, &salt);

    if constant_time_eq(&actual, &expected) {
        rec.failed_tries = 0;
        rec.locked_until_epoch = 0;
        save_record(&rec)?;
        return Ok(PinVerifyResult {
            ok: true,
            locked_out: false,
            remaining_lockout_sec: 0,
            remaining_tries: MAX_TRIES,
        });
    }

    rec.failed_tries += 1;
    if rec.failed_tries >= MAX_TRIES {
        rec.locked_until_epoch = now_epoch + LOCKOUT_SECONDS;
        save_record(&rec)?;
        return Ok(PinVerifyResult {
            ok: false,
            locked_out: true,
            remaining_lockout_sec: LOCKOUT_SECONDS,
            remaining_tries: 0,
        });
    }

    save_record(&rec)?;
    Ok(PinVerifyResult {
        ok: false,
        locked_out: false,
        remaining_lockout_sec: 0,
        remaining_tries: MAX_TRIES - rec.failed_tries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parental_pin_spec_cases() {
        let valid = ["123456", "000000"];
        let invalid = ["1234", "12345", "1234567", "12345678", "12a456", " 12345", ""];
        for p in valid {
            assert!(is_valid_new_pin(p), "expected valid: {p}");
        }
        for p in invalid {
            assert!(!is_valid_new_pin(p), "expected invalid: {p}");
        }
    }
}
