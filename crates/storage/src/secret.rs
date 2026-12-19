use std::sync::atomic::Ordering;
use std::sync::atomic::compiler_fence;

use crate::error::StorageError;
use crate::error::StorageResult;

const MAGIC_DPAPI_V1: &[u8; 8] = b"O1DPAPI\x01";
const MAGIC_PLAIN_V1: &[u8; 8] = b"O1PLAIN\x01";

#[cfg(windows)]
const DPAPI_ENTROPY: &[u8] = b"OpenO1.LocalVault.v1";

/// Best-effort volatile byte zeroization to minimize plaintext secret lifetime in RAM.
fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid mutable reference inside `buf`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Returns a non-sensitive masked display hint (e.g. `sk-***abcd`), never exposing the full secret.
pub fn mask_secret(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}***{suffix}")
}

/// Pluggable local secret protection backend (Windows DPAPI on Windows, explicit tagged fallback
/// on non-Windows platforms).
pub trait SecretProtector: Send + Sync {
    fn protect(&self, plaintext: &[u8]) -> StorageResult<Vec<u8>>;
    fn unprotect(&self, ciphertext: &[u8]) -> StorageResult<Vec<u8>>;
    fn backend_name(&self) -> &'static str;
}

/// Platform-default local secret store.
///
/// - On Windows: protects secrets with user-scoped Windows DPAPI (`CryptProtectData` /
///   `CryptUnprotectData`) with `CRYPTPROTECT_UI_FORBIDDEN` and application entropy.
/// - On non-Windows: clean fallback envelope (`O1PLAIN\x01`) so cross-platform builds/tests work
///   while preserving envelope version tagging.
#[derive(Clone)]
pub struct SecretStore {
    backend: std::sync::Arc<dyn SecretProtector>,
}

impl Default for SecretStore {
    fn default() -> Self {
        Self::platform_default()
    }
}

impl SecretStore {
    pub fn platform_default() -> Self {
        #[cfg(windows)]
        {
            Self {
                backend: std::sync::Arc::new(WindowsDpapiProtector),
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                backend: std::sync::Arc::new(FallbackPlainProtector),
            }
        }
    }

    pub fn with_backend(backend: std::sync::Arc<dyn SecretProtector>) -> Self {
        Self { backend }
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    pub fn protect_bytes(&self, plaintext: &[u8]) -> StorageResult<Vec<u8>> {
        self.backend.protect(plaintext)
    }

    pub fn unprotect_bytes(&self, ciphertext: &[u8]) -> StorageResult<Vec<u8>> {
        self.backend.unprotect(ciphertext)
    }

    pub fn protect_str(&self, plaintext: &str) -> StorageResult<Vec<u8>> {
        self.protect_bytes(plaintext.as_bytes())
    }

    pub fn unprotect_str(&self, ciphertext: &[u8]) -> StorageResult<String> {
        let mut raw = self.unprotect_bytes(ciphertext)?;
        match String::from_utf8(raw.clone()) {
            Ok(s) => {
                zeroize_bytes(&mut raw);
                Ok(s)
            }
            Err(err) => {
                zeroize_bytes(&mut raw);
                Err(StorageError::Secret(format!(
                    "decrypted secret is not valid UTF-8: {err}"
                )))
            }
        }
    }
}

#[cfg(windows)]
struct WindowsDpapiProtector;

#[cfg(windows)]
impl SecretProtector for WindowsDpapiProtector {
    fn protect(&self, plaintext: &[u8]) -> StorageResult<Vec<u8>> {
        use std::ptr::null;
        use std::ptr::null_mut;

        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;
        use windows_sys::Win32::Security::Cryptography::CRYPTPROTECT_UI_FORBIDDEN;
        use windows_sys::Win32::Security::Cryptography::CryptProtectData;

        let cb_in = u32::try_from(plaintext.len())
            .map_err(|_| StorageError::Secret("secret exceeds u32 length".to_string()))?;
        let data_in = CRYPT_INTEGER_BLOB {
            cbData: cb_in,
            pbData: if plaintext.is_empty() {
                null_mut()
            } else {
                plaintext.as_ptr().cast_mut()
            },
        };
        let entropy = CRYPT_INTEGER_BLOB {
            cbData: DPAPI_ENTROPY.len() as u32,
            pbData: DPAPI_ENTROPY.as_ptr().cast_mut(),
        };
        let mut data_out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };

        // SAFETY: `data_in` and `entropy` point to valid buffers for the duration of the call;
        // `data_out` is populated by Windows and freed below via `LocalFree`.
        let ok = unsafe {
            CryptProtectData(
                &data_in,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut data_out,
            )
        };
        if ok == 0 {
            return Err(StorageError::Secret(format!(
                "CryptProtectData failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let mut out = Vec::with_capacity(MAGIC_DPAPI_V1.len() + data_out.cbData as usize);
        out.extend_from_slice(MAGIC_DPAPI_V1);
        if !data_out.pbData.is_null() && data_out.cbData > 0 {
            // SAFETY: DPAPI returned `cbData` valid bytes at `pbData`.
            let slice =
                unsafe { std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize) };
            out.extend_from_slice(slice);
        }
        if !data_out.pbData.is_null() {
            // SAFETY: DPAPI allocated `pbData` with LocalAlloc; must be freed with LocalFree.
            unsafe { LocalFree(data_out.pbData.cast()) };
        }
        Ok(out)
    }

    fn unprotect(&self, ciphertext: &[u8]) -> StorageResult<Vec<u8>> {
        use std::ptr::null;
        use std::ptr::null_mut;

        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;
        use windows_sys::Win32::Security::Cryptography::CRYPTPROTECT_UI_FORBIDDEN;
        use windows_sys::Win32::Security::Cryptography::CryptUnprotectData;

        if let Some(payload) = ciphertext.strip_prefix(MAGIC_PLAIN_V1) {
            return Ok(payload.to_vec());
        }
        let payload = ciphertext.strip_prefix(MAGIC_DPAPI_V1).ok_or_else(|| {
            StorageError::Secret("unrecognized secret envelope header".to_string())
        })?;

        let cb_in = u32::try_from(payload.len())
            .map_err(|_| StorageError::Secret("ciphertext exceeds u32 length".to_string()))?;
        let data_in = CRYPT_INTEGER_BLOB {
            cbData: cb_in,
            pbData: if payload.is_empty() {
                null_mut()
            } else {
                payload.as_ptr().cast_mut()
            },
        };
        let entropy = CRYPT_INTEGER_BLOB {
            cbData: DPAPI_ENTROPY.len() as u32,
            pbData: DPAPI_ENTROPY.as_ptr().cast_mut(),
        };
        let mut data_out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };

        // SAFETY: `data_in` and `entropy` remain valid for the duration of the call;
        // `data_out` is allocated by Windows and wiped + freed below via `LocalFree`.
        let ok = unsafe {
            CryptUnprotectData(
                &data_in,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut data_out,
            )
        };
        if ok == 0 {
            return Err(StorageError::Secret(format!(
                "CryptUnprotectData failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let mut plain = Vec::with_capacity(data_out.cbData as usize);
        if !data_out.pbData.is_null() && data_out.cbData > 0 {
            // SAFETY: DPAPI returned `cbData` valid mutable bytes at `pbData`.
            let slice = unsafe {
                std::slice::from_raw_parts_mut(data_out.pbData, data_out.cbData as usize)
            };
            plain.extend_from_slice(slice);
            zeroize_bytes(slice);
        }
        if !data_out.pbData.is_null() {
            // SAFETY: DPAPI allocated `pbData` with LocalAlloc; must be freed with LocalFree.
            unsafe { LocalFree(data_out.pbData.cast()) };
        }
        Ok(plain)
    }

    fn backend_name(&self) -> &'static str {
        "windows_dpapi"
    }
}

/// Non-Windows fallback secret protector (also usable in tests if explicitly injected).
pub struct FallbackPlainProtector;

impl SecretProtector for FallbackPlainProtector {
    fn protect(&self, plaintext: &[u8]) -> StorageResult<Vec<u8>> {
        let mut out = Vec::with_capacity(MAGIC_PLAIN_V1.len() + plaintext.len());
        out.extend_from_slice(MAGIC_PLAIN_V1);
        out.extend_from_slice(plaintext);
        Ok(out)
    }

    fn unprotect(&self, ciphertext: &[u8]) -> StorageResult<Vec<u8>> {
        if let Some(payload) = ciphertext.strip_prefix(MAGIC_PLAIN_V1) {
            return Ok(payload.to_vec());
        }
        if ciphertext.starts_with(MAGIC_DPAPI_V1) {
            return Err(StorageError::Secret(
                "cannot decrypt Windows DPAPI secret on non-Windows host".to_string(),
            ));
        }
        Err(StorageError::Secret(
            "unrecognized secret envelope header".to_string(),
        ))
    }

    fn backend_name(&self) -> &'static str {
        "fallback_plain"
    }
}
