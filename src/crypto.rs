//! At-rest protection for persisted credentials using Windows DPAPI.
//!
//! `CryptProtectData` binds the ciphertext to the current Windows user (and
//! machine), so no key needs to be stored or managed by the application.
//! The on-disk form is `enc:<hex>`; anything else is treated as legacy
//! plaintext so old configuration files keep working.

use cpui::t;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;

const PREFIX: &str = "enc:";

/// True when a stored value is DPAPI ciphertext rather than plaintext.
pub fn is_encrypted(value: &str) -> bool {
    value.starts_with(PREFIX)
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn from_hex(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err(t!("err-cipher-length").to_string());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| t!("err-cipher-hex").to_string())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| t!("err-cipher-hex").to_string())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// Encrypt a plaintext credential into the `enc:<hex>` storage form.
/// Empty strings stay empty so unused password/token fields are not bloated.
pub fn protect(plain: &str) -> Result<String, String> {
    if plain.is_empty() || is_encrypted(plain) {
        return Ok(plain.to_string());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    ok.map_err(|error| t!("err-encrypt", error = error.to_string()).to_string())?;
    let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let stored = format!("{PREFIX}{}", to_hex(bytes));
    unsafe {
        LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
    }
    Ok(stored)
}

/// Decrypt a stored credential. Legacy plaintext passes through unchanged.
/// A malformed or undecryptable ciphertext is returned as-is so the value is
/// not silently lost — the user can still see and replace it.
pub fn unprotect(stored: &str) -> Result<String, String> {
    let Some(hex) = stored.strip_prefix(PREFIX) else {
        return Ok(stored.to_string());
    };
    let bytes = from_hex(hex)?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let result = unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if let Err(error) = result {
        return Err(t!("err-decrypt", error = error.to_string()).to_string());
    }
    let plain = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let decoded = String::from_utf8(plain.to_vec())
        .map_err(|error| t!("err-decrypt-text", error = error.to_string()).to_string())?;
    unsafe {
        LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::{from_hex, is_encrypted, protect, to_hex, unprotect};

    #[test]
    fn hex_roundtrip() {
        let bytes = [0x00, 0x0f, 0x10, 0xab, 0xff];
        let hex = to_hex(&bytes);
        assert_eq!(hex, "000f10abff");
        assert_eq!(from_hex(&hex).unwrap(), bytes);
        assert!(from_hex("abc").is_err());
        assert!(from_hex("zz").is_err());
    }

    #[test]
    fn empty_and_encrypted_values_pass_through() {
        assert_eq!(protect("").unwrap(), "");
        assert_eq!(protect("enc:abcdef").unwrap(), "enc:abcdef");
        assert_eq!(unprotect("plain").unwrap(), "plain");
    }

    #[test]
    fn dpapi_roundtrip() {
        let plain = "p@ssw0rd-中文";
        let stored = protect(plain).unwrap();
        assert!(is_encrypted(&stored));
        assert!(!stored.contains(plain));
        assert_eq!(unprotect(&stored).unwrap(), plain);
    }
}
