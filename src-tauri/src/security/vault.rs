use crate::error::{AppError, AppResult};
use crate::models::{M3uCredentials, SourceCredentials, XtreamCredentials};

#[cfg(windows)]
#[cfg_attr(feature = "perf-fixtures", allow(dead_code))]
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{GetLastError, LocalFree, ERROR_NOT_FOUND, FILETIME, HLOCAL};
    use windows::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    // Unit tests get their own Credential Manager namespace: the PIN tests delete the PIN entry
    // and the envelope test creates a database key, which must never touch the real ones.
    #[cfg(not(test))]
    const TARGET_PREFIX: &str = "EchoStreamTV/";
    #[cfg(test)]
    const TARGET_PREFIX: &str = "EchoStreamTV-test/";

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn dpapi_encrypt(plaintext: &[u8]) -> AppResult<Vec<u8>> {
        if plaintext.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let res = unsafe {
            CryptProtectData(
                &mut input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if res.is_err() {
            return Err(AppError::Security(format!(
                "DPAPI CryptProtectData failed: {:?}",
                unsafe { GetLastError() }
            )));
        }
        let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
        let vec = slice.to_vec();
        unsafe {
            let _ = LocalFree(HLOCAL(output.pbData as *mut c_void));
        }
        Ok(vec)
    }

    pub fn dpapi_decrypt(blob: &[u8]) -> AppResult<Vec<u8>> {
        if blob.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: blob.len() as u32,
            pbData: blob.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let res = unsafe {
            CryptUnprotectData(
                &mut input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if res.is_err() {
            return Err(AppError::Security(format!(
                "DPAPI CryptUnprotectData failed: {:?}",
                unsafe { GetLastError() }
            )));
        }
        let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
        let vec = slice.to_vec();
        unsafe {
            let _ = LocalFree(HLOCAL(output.pbData as *mut c_void));
        }
        Ok(vec)
    }

    pub fn store_secret(key: &str, plaintext: &[u8]) -> AppResult<()> {
        let encrypted = dpapi_encrypt(plaintext)?;
        let target_name = format!("{TARGET_PREFIX}{key}");
        let mut target_w = to_wide(&target_name);
        let mut user_w = to_wide("EchoStreamTV");

        // Windows Credential Manager has a 2560-byte CredentialBlob limit.
        // If larger, store the DPAPI-encrypted blob in %LOCALAPPDATA%\EchoStreamTV\vault\<key>
        // and store a tiny DPAPI-sealed marker in Credential Manager.
        if encrypted.len() > 2400 {
            let vault_dir = crate::db::app_data_dir()?.join("vault");
            std::fs::create_dir_all(&vault_dir)?;
            let safe_name = key.replace(['/', '\\', ':'], "_");
            let file_path = vault_dir.join(format!("{safe_name}.dpapi"));
            std::fs::write(&file_path, &encrypted)?;
            let marker = format!("FILE:{}", file_path.to_string_lossy());
            let marker_enc = dpapi_encrypt(marker.as_bytes())?;
            return write_cred_blob(&mut target_w, &mut user_w, &marker_enc);
        }

        write_cred_blob(&mut target_w, &mut user_w, &encrypted)
    }

    fn write_cred_blob(target_w: &mut [u16], user_w: &mut [u16], blob: &[u8]) -> AppResult<()> {
        let mut buf = blob.to_vec();
        let cred = CREDENTIALW {
            Flags: Default::default(),
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target_w.as_mut_ptr()),
            Comment: PWSTR::null(),
            LastWritten: FILETIME::default(),
            CredentialBlobSize: buf.len() as u32,
            CredentialBlob: buf.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: null_mut(),
            TargetAlias: PWSTR::null(),
            UserName: PWSTR(user_w.as_mut_ptr()),
        };
        unsafe {
            CredWriteW(&cred, 0)
                .map_err(|e| AppError::Security(format!("CredWriteW failed: {e}")))?;
        }
        Ok(())
    }

    pub fn load_secret(key: &str) -> AppResult<Option<Vec<u8>>> {
        let target_name = format!("{TARGET_PREFIX}{key}");
        let target_w = to_wide(&target_name);
        let mut cred_ptr: *mut CREDENTIALW = null_mut();
        let res = unsafe { CredReadW(PCWSTR(target_w.as_ptr()), CRED_TYPE_GENERIC, 0, &mut cred_ptr) };
        if let Err(err) = res {
            if err.code() == ERROR_NOT_FOUND.to_hresult() {
                return Ok(None);
            }
            return Err(AppError::Security(format!("CredReadW failed: {err}")));
        }

        let blob_vec = unsafe {
            let cred = &*cred_ptr;
            let slice = std::slice::from_raw_parts(
                cred.CredentialBlob,
                cred.CredentialBlobSize as usize,
            );
            let v = slice.to_vec();
            CredFree(cred_ptr as *const c_void);
            v
        };

        let plain = dpapi_decrypt(&blob_vec)?;
        if let Ok(s) = std::str::from_utf8(&plain) {
            if let Some(path) = s.strip_prefix("FILE:") {
                let file_blob = std::fs::read(path)?;
                return Ok(Some(dpapi_decrypt(&file_blob)?));
            }
        }
        Ok(Some(plain))
    }

    pub fn delete_secret(key: &str) -> AppResult<()> {
        // Also remove any overflow vault file if present
        if let Ok(dir) = crate::db::app_data_dir() {
            let safe_name = key.replace(['/', '\\', ':'], "_");
            let file_path = dir.join("vault").join(format!("{safe_name}.dpapi"));
            let _ = std::fs::remove_file(file_path);
        }
        let target_name = format!("{TARGET_PREFIX}{key}");
        let target_w = to_wide(&target_name);
        let res = unsafe { CredDeleteW(PCWSTR(target_w.as_ptr()), CRED_TYPE_GENERIC, 0) };
        if let Err(err) = res {
            if err.code() != ERROR_NOT_FOUND.to_hresult() {
                return Err(AppError::Security(format!("CredDeleteW failed: {err}")));
            }
        }
        Ok(())
    }
}

/// Benchmark and journey builds (feature `perf-fixtures`, P2-01, P4-20) never touch the
/// Credential Manager: each secret is a DPAPI file in the profile's own `vault` folder, so a
/// throwaway profile takes its secrets (an account's URL, the PIN) with it.
#[cfg(feature = "perf-fixtures")]
mod profile_impl {
    use super::*;

    fn path(key: &str) -> AppResult<std::path::PathBuf> {
        let dir = crate::db::app_data_dir()?.join("vault");
        std::fs::create_dir_all(&dir)?;
        Ok(dir.join(format!("{}.dpapi", key.replace(['/', '\\', ':'], "_"))))
    }

    pub fn store_secret(key: &str, plaintext: &[u8]) -> AppResult<()> {
        std::fs::write(path(key)?, win_impl::dpapi_encrypt(plaintext)?)?;
        Ok(())
    }

    pub fn load_secret(key: &str) -> AppResult<Option<Vec<u8>>> {
        match std::fs::read(path(key)?) {
            Ok(blob) => Ok(Some(win_impl::dpapi_decrypt(&blob)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn delete_secret(key: &str) -> AppResult<()> {
        match std::fs::remove_file(path(key)?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

pub use win_impl::{dpapi_decrypt, dpapi_encrypt};
#[cfg(not(feature = "perf-fixtures"))]
pub use win_impl::{delete_secret, load_secret, store_secret};
#[cfg(feature = "perf-fixtures")]
pub use profile_impl::{delete_secret, load_secret, store_secret};

pub struct ZeroizingSourceCredentials(SourceCredentials);

impl ZeroizingSourceCredentials {
    pub fn new(creds: SourceCredentials) -> Self {
        Self(creds)
    }

    pub fn clone_inner(&self) -> SourceCredentials {
        self.0.clone()
    }
}

fn zeroize_string(s: &mut String) {
    // SAFETY: Overwriting UTF-8 bytes with 0x00 preserves valid UTF-8, and we clear() immediately.
    unsafe {
        let bytes = s.as_bytes_mut();
        for b in bytes.iter_mut() {
            std::ptr::write_volatile(b, 0u8);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

impl Drop for ZeroizingSourceCredentials {
    fn drop(&mut self) {
        match &mut self.0 {
            SourceCredentials::Xtream(x) => {
                zeroize_string(&mut x.server);
                zeroize_string(&mut x.username);
                zeroize_string(&mut x.password);
                zeroize_string(&mut x.epg_url);
            }
            SourceCredentials::M3u(m) => {
                zeroize_string(&mut m.playlist_url);
                zeroize_string(&mut m.epg_url);
            }
        }
    }
}

pub fn store_source_credentials(source_id: &str, creds: &SourceCredentials) -> AppResult<()> {
    let json = serde_json::to_vec(creds)?;
    store_secret(&format!("source/{source_id}"), &json)
}

pub fn load_source_credentials(source_id: &str) -> AppResult<Option<SourceCredentials>> {
    match load_secret(&format!("source/{source_id}"))? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

pub fn delete_source_credentials(source_id: &str) -> AppResult<()> {
    delete_secret(&format!("source/{source_id}"))
}

pub fn store_xtream_credentials(source_id: &str, creds: &XtreamCredentials) -> AppResult<()> {
    store_source_credentials(source_id, &SourceCredentials::Xtream(creds.clone()))
}

pub fn store_m3u_credentials(source_id: &str, creds: &M3uCredentials) -> AppResult<()> {
    store_source_credentials(source_id, &SourceCredentials::M3u(creds.clone()))
}

const DB_SECRET_PREFIX: &[u8; 3] = b"AE1";
static DB_AES_KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
static DB_AES_CIPHER: std::sync::OnceLock<aes_gcm::Aes256Gcm> = std::sync::OnceLock::new();
static DB_AES_INIT_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn get_db_aes_key() -> AppResult<&'static [u8; 32]> {
    if let Some(k) = DB_AES_KEY.get() {
        return Ok(k);
    }
    let _guard = DB_AES_INIT_LOCK.lock();
    if let Some(k) = DB_AES_KEY.get() {
        return Ok(k);
    }
    // Benchmark builds (feature `perf-fixtures`, P2-01) never touch the Credential Manager: they
    // use a key that is never stored, and refuse to run without the opt-in variable. A 64-digit
    // hex value is that key (the journeys relaunch the app on one profile, P4-20); any other value
    // gets a random one.
    #[cfg(feature = "perf-fixtures")]
    {
        let Some(opt_in) = std::env::var_os("ECHOSTREAM_EPHEMERAL_DB_KEY") else {
            return Err(AppError::Security(
                "perf-fixtures build: set ECHOSTREAM_EPHEMERAL_DB_KEY=1 (the Credential Manager is never used)".into(),
            ));
        };
        let arr = parse_hex_key(&opt_in.to_string_lossy()).unwrap_or_else(|| {
            let mut arr = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut arr);
            arr
        });
        let _ = DB_AES_KEY.set(arr);
        return Ok(DB_AES_KEY.get().expect("DB_AES_KEY initialized"));
    }
    #[allow(unreachable_code)]
    let key = resolve_db_key(
        || load_secret(&db_key_name()),
        |key| store_secret(&db_key_name(), key),
    )?;
    let _ = DB_AES_KEY.set(key);
    Ok(DB_AES_KEY.get().expect("DB_AES_KEY initialized"))
}

/// 64 hex digits as a 32-byte key; anything else is None.
#[cfg_attr(not(feature = "perf-fixtures"), allow(dead_code))]
fn parse_hex_key(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

const DB_AES_KEY_NAME: &str = "db_aes_key";

/// Credential Manager entry of the database key. Debug builds can point it elsewhere with
/// `ECHOSTREAM_DEBUG_DB_KEY_NAME`, so app tests never touch the real key.
fn db_key_name() -> String {
    #[cfg(debug_assertions)]
    if let Ok(name) = std::env::var("ECHOSTREAM_DEBUG_DB_KEY_NAME") {
        if !name.is_empty() {
            return name;
        }
    }
    DB_AES_KEY_NAME.to_string()
}
const DB_KEY_UNREADABLE: &str = "vault key unreadable";

/// Decides what to do with the stored database key (P1-22). A 32-byte entry is used; a missing
/// entry means first run, so a key is generated and stored; anything else is an error and the
/// entry is left alone. Overwriting it would make every secret encrypted with it unreadable for
/// good, while the entry might still be recoverable.
fn resolve_db_key(
    load: impl FnOnce() -> AppResult<Option<Vec<u8>>>,
    store: impl FnOnce(&[u8; 32]) -> AppResult<()>,
) -> AppResult<[u8; 32]> {
    match load()? {
        Some(bytes) if bytes.len() == 32 => {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            Ok(arr)
        }
        None => {
            let mut arr = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut arr);
            store(&arr)?;
            Ok(arr)
        }
        Some(bytes) => Err(AppError::Security(format!(
            "{DB_KEY_UNREADABLE}: the stored database key is {} bytes, expected 32",
            bytes.len()
        ))),
    }
}

/// Whether saved stream addresses can be decrypted. `Err` carries a message for the UI.
pub fn db_key_status() -> Result<(), String> {
    get_db_aes_key().map(|_| ()).map_err(|e| e.to_string())
}

/// Recovery for an unreadable database key, only after the user confirmed it in the UI. Refuses
/// while the key is readable. The old entry is kept, DPAPI-protected, in
/// `vault/db_aes_key.unreadable-<unix time>.dpapi` before a new key replaces it; secrets encrypted
/// with the old key come back when the sources are refreshed.
pub fn reset_unreadable_db_key() -> AppResult<()> {
    let _guard = DB_AES_INIT_LOCK.lock();
    if DB_AES_KEY.get().is_some() {
        return Err(AppError::Security("the database key is readable; nothing to reset".into()));
    }
    let name = db_key_name();
    let old = match load_secret(&name) {
        Ok(Some(bytes)) if bytes.len() == 32 => {
            return Err(AppError::Security("the database key is readable; nothing to reset".into()));
        }
        Ok(old) => old,
        // DPAPI could not open the entry (for example another Windows account): nothing to back up.
        Err(_) => None,
    };
    if let Some(old) = old.filter(|b| !b.is_empty()) {
        let dir = crate::db::app_data_dir()?.join("vault");
        std::fs::create_dir_all(&dir)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let safe = name.replace(['/', '\\', ':'], "_");
        std::fs::write(dir.join(format!("{safe}.unreadable-{stamp}.dpapi")), dpapi_encrypt(&old)?)?;
    }
    delete_secret(&name)?;
    let mut arr = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut arr);
    store_secret(&name, &arr)?;
    let _ = DB_AES_KEY.set(arr);
    Ok(())
}

fn get_db_aes_cipher() -> AppResult<&'static aes_gcm::Aes256Gcm> {
    use aes_gcm::{aead::KeyInit, Aes256Gcm};
    if let Some(c) = DB_AES_CIPHER.get() {
        return Ok(c);
    }
    let key = get_db_aes_key()?;
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AppError::Security(format!("AES key init failed: {e}")))?;
    let _ = DB_AES_CIPHER.set(cipher);
    Ok(DB_AES_CIPHER.get().expect("DB_AES_CIPHER initialized"))
}

pub fn encrypt_db_secret(plaintext: &[u8]) -> AppResult<Vec<u8>> {
    use aes_gcm::{aead::Aead, Nonce};
    if plaintext.is_empty() {
        return Ok(Vec::new());
    }
    let cipher = get_db_aes_cipher()?;
    let mut nonce_bytes = [0u8; 12];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ct = cipher
        .encrypt(nonce, plaintext)
        .map_err(|e| AppError::Security(format!("AES encrypt failed: {e}")))?;
    let mut out = Vec::with_capacity(DB_SECRET_PREFIX.len() + nonce_bytes.len() + ct.len());
    out.extend_from_slice(DB_SECRET_PREFIX);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn decrypt_db_secret(blob: &[u8]) -> AppResult<Vec<u8>> {
    use aes_gcm::{aead::Aead, Nonce};
    if blob.is_empty() {
        return Ok(Vec::new());
    }
    if blob.starts_with(DB_SECRET_PREFIX) {
        if blob.len() < DB_SECRET_PREFIX.len() + 12 {
            return Err(AppError::Security("Corrupt AES-256-GCM db secret blob".into()));
        }
        let cipher = get_db_aes_cipher()?;
        let nonce = Nonce::from_slice(&blob[DB_SECRET_PREFIX.len()..DB_SECRET_PREFIX.len() + 12]);
        let ct = &blob[DB_SECRET_PREFIX.len() + 12..];
        cipher
            .decrypt(nonce, ct)
            .map_err(|e| AppError::Security(format!("AES decrypt failed: {e}")))
    } else {
        dpapi_decrypt(blob)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_benchmark_key_is_exactly_64_hex_digits() {
        let k = parse_hex_key(&"0f".repeat(32)).expect("64 hex digits");
        assert_eq!(k, [0x0f; 32]);
        assert_eq!(parse_hex_key(&format!(" {} ", "AB".repeat(32))), Some([0xab; 32]));
        for bad in ["1", "", &"0f".repeat(31), &"0f".repeat(33), &"zz".repeat(32), &"é".repeat(32)] {
            assert_eq!(parse_hex_key(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn dpapi_and_credential_manager_roundtrip() {
        let key = "__test_echostream_unit_secret";
        let payload = b"super-secret-xtream-password-!@#";
        store_secret(key, payload).expect("store_secret");
        let loaded = load_secret(key).expect("load_secret").expect("should exist");
        assert_eq!(loaded, payload);
        delete_secret(key).expect("delete_secret");
        assert!(load_secret(key).expect("load after delete").is_none());
    }

    #[test]
    fn db_key_of_the_wrong_length_is_an_error_and_is_never_overwritten() {
        use std::cell::Cell;
        let stored = Cell::new(false);
        let r = resolve_db_key(|| Ok(Some(vec![7u8; 16])), |_| {
            stored.set(true);
            Ok(())
        });
        let err = r.expect_err("a 16-byte key must not be used");
        assert!(err.to_string().contains("vault key unreadable"), "{err}");
        assert!(!stored.get(), "store_secret must not be called when an entry exists");

        // An empty entry is still an entry.
        let r = resolve_db_key(|| Ok(Some(Vec::new())), |_| {
            stored.set(true);
            Ok(())
        });
        assert!(r.is_err());
        assert!(!stored.get());

        // A read failure (for example DPAPI refusing the entry) is passed on, never overwritten.
        let r = resolve_db_key(|| Err(AppError::Security("CredReadW failed".into())), |_| {
            stored.set(true);
            Ok(())
        });
        assert!(r.is_err());
        assert!(!stored.get());
    }

    #[test]
    fn db_key_is_generated_and_stored_only_on_first_run() {
        use std::cell::Cell;
        let stored = Cell::new(None::<[u8; 32]>);
        let key = resolve_db_key(|| Ok(None), |k| {
            stored.set(Some(*k));
            Ok(())
        })
        .expect("first run");
        assert_eq!(stored.get(), Some(key));

        let existing = [9u8; 32];
        let stored = Cell::new(false);
        let key = resolve_db_key(|| Ok(Some(existing.to_vec())), |_| {
            stored.set(true);
            Ok(())
        })
        .expect("existing key");
        assert_eq!(key, existing);
        assert!(!stored.get());
    }

    #[test]
    fn db_secret_envelope_and_dpapi_fallback_roundtrip() {
        let payload = b"http://stream.example.com/live/user/pass/1234.ts";
        let enc = encrypt_db_secret(payload).expect("encrypt_db_secret");
        assert!(enc.starts_with(b"AE1"));
        let dec = decrypt_db_secret(&enc).expect("decrypt_db_secret AE1");
        assert_eq!(dec, payload);

        // Legacy DPAPI blob fallback
        let legacy = dpapi_encrypt(payload).expect("dpapi_encrypt");
        let dec_legacy = decrypt_db_secret(&legacy).expect("decrypt_db_secret legacy");
        assert_eq!(dec_legacy, payload);
    }

    #[test]
    fn zeroizing_source_credentials_roundtrip_and_drop() {
        let xtream = SourceCredentials::Xtream(XtreamCredentials {
            server: "https://example.com:8080".into(),
            username: "alice".into(),
            password: "secret_password".into(),
            epg_url: String::new(),
        });
        {
            let z = ZeroizingSourceCredentials::new(xtream);
            match z.clone_inner() {
                SourceCredentials::Xtream(c) => {
                    assert_eq!(c.server, "https://example.com:8080");
                    assert_eq!(c.username, "alice");
                    assert_eq!(c.password, "secret_password");
                }
                _ => panic!("expected Xtream"),
            }
        }

        let m3u = SourceCredentials::M3u(M3uCredentials {
            playlist_url: "https://example.com/list.m3u".into(),
            epg_url: "https://example.com/epg.xml".into(),
        });
        {
            let z = ZeroizingSourceCredentials::new(m3u);
            match z.clone_inner() {
                SourceCredentials::M3u(c) => {
                    assert_eq!(c.playlist_url, "https://example.com/list.m3u");
                    assert_eq!(c.epg_url, "https://example.com/epg.xml");
                }
                _ => panic!("expected M3u"),
            }
        }
    }
}
