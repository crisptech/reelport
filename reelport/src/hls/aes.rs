//! AES-128-CBC decryption for HLS segments by Windows' own cryptography (BCrypt, bcrypt.dll; FIPS 197 AES in the
//! CBC mode of SP 800-38A), declared by hand like the rest of the Windows pieces. Elsewhere the AES is
//! `hash`'s.
//! HLS pads each segment with PKCS #7 (RFC 8216 4.3.2.4): BCrypt takes the padding off and refuses a segment whose
//! padding is wrong (what a wrong key gives, nearly always).

#![allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms)]

#[cfg(windows)]
use bcrypt::decrypt as undo;
#[cfg(all(test, windows))]
pub use bcrypt::encrypt;

#[cfg(all(test, not(windows)))]
pub use crate::hash::aes_cbc_encrypt as encrypt;

#[cfg(not(windows))]
fn undo(key: &[u8; 16], iv: &[u8; 16], data: &[u8], padded: bool) -> Result<Vec<u8>, String> {
    crate::hash::aes_cbc_decrypt(key, iv, data, padded).ok_or_else(|| "AES couldn't decrypt the HLS segment (its padding is wrong: a wrong key, or a damaged segment)".into())
}

/// `data` decrypted with AES-128-CBC (`key`, `iv`) and its PKCS #7 padding taken off. A length that is no
/// multiple of 16 or a wrong padding (a wrong key, a damaged segment) is an error.
pub fn decrypt_cbc(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, String> {
    decrypt(key, iv, data, true)
}

/// As decrypt_cbc, with `padded` false: no padding taken off (whole blocks in, whole blocks out).
pub fn decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8], padded: bool) -> Result<Vec<u8>, String> {
    if data.is_empty() || !data.len().is_multiple_of(16) {
        return Err(format!("can't decrypt an HLS segment of {} octets: AES-128 takes whole 16-octet blocks", data.len()));
    }
    if data.len() > u32::MAX as usize {
        return Err("an HLS segment too large to decrypt".into());
    }
    undo(key, iv, data, padded)
}

#[cfg(windows)]
mod bcrypt {
    use std::ffi::c_void;

    type BCRYPT_HANDLE = *mut c_void;
    type NTSTATUS = i32;
    const BCRYPT_BLOCK_PADDING: u32 = 0x0000_0001;

    windows_api! {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptOpenAlgorithmProvider(alg: *mut BCRYPT_HANDLE, id: *const u16, implementation: *const u16, flags: u32) -> NTSTATUS;
            fn BCryptCloseAlgorithmProvider(alg: BCRYPT_HANDLE, flags: u32) -> NTSTATUS;
            fn BCryptSetProperty(object: BCRYPT_HANDLE, property: *const u16, input: *const u8, len: u32, flags: u32) -> NTSTATUS;
            fn BCryptGenerateSymmetricKey(alg: BCRYPT_HANDLE, key: *mut BCRYPT_HANDLE, object: *mut u8, object_len: u32, secret: *const u8, secret_len: u32, flags: u32) -> NTSTATUS;
            fn BCryptDestroyKey(key: BCRYPT_HANDLE) -> NTSTATUS;
            fn BCryptDecrypt(key: BCRYPT_HANDLE, input: *const u8, input_len: u32, padding: *const c_void, iv: *mut u8, iv_len: u32, output: *mut u8, output_len: u32, result: *mut u32, flags: u32) -> NTSTATUS;
            #[cfg(test)]
            fn BCryptEncrypt(key: BCRYPT_HANDLE, input: *const u8, input_len: u32, padding: *const c_void, iv: *mut u8, iv_len: u32, output: *mut u8, output_len: u32, result: *mut u32, flags: u32) -> NTSTATUS;
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// An AES key in CBC mode, its algorithm handle with it; both given back when dropped.
    struct Key {
        alg: BCRYPT_HANDLE,
        key: BCRYPT_HANDLE,
    }

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: handles BCrypt gave and nothing else frees
            unsafe {
                if !self.key.is_null() {
                    BCryptDestroyKey(self.key);
                }
                if !self.alg.is_null() {
                    BCryptCloseAlgorithmProvider(self.alg, 0);
                }
            }
        }
    }

    fn failed(what: &str, status: NTSTATUS) -> String {
        format!("Windows' AES couldn't decrypt the HLS segment ({what}: status 0x{:08x})", status as u32)
    }

    impl Key {
        fn new(secret: &[u8; 16]) -> Result<Key, String> {
            let mut k = Key { alg: std::ptr::null_mut(), key: std::ptr::null_mut() };
            let aes = wide("AES");
            // SAFETY: a NUL-terminated algorithm name; BCrypt writes the handle
            let s = unsafe { BCryptOpenAlgorithmProvider(&mut k.alg, aes.as_ptr(), std::ptr::null(), 0) };
            if s < 0 {
                return Err(failed("opening AES", s));
            }
            let (prop, mode) = (wide("ChainingMode"), wide("ChainingModeCBC"));
            // SAFETY: the property's value is the NUL-terminated mode name, its length in octets with the NUL
            let s = unsafe { BCryptSetProperty(k.alg, prop.as_ptr(), mode.as_ptr().cast(), (mode.len() * 2) as u32, 0) };
            if s < 0 {
                return Err(failed("CBC mode", s));
            }
            // SAFETY: BCrypt keeps the key object itself (no buffer given); the secret is 16 octets
            let s = unsafe { BCryptGenerateSymmetricKey(k.alg, &mut k.key, std::ptr::null_mut(), 0, secret.as_ptr(), 16, 0) };
            if s < 0 {
                return Err(failed("the key", s));
            }
            Ok(k)
        }
    }

    pub fn decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8], padded: bool) -> Result<Vec<u8>, String> {
        let k = Key::new(key)?;
        let mut iv = *iv;
        let mut out = vec![0u8; data.len()];
        let mut n = 0u32;
        // SAFETY: input and output buffers of data.len() octets; BCrypt updates the 16-octet IV in place
        let s = unsafe { BCryptDecrypt(k.key, data.as_ptr(), data.len() as u32, std::ptr::null(), iv.as_mut_ptr(), 16, out.as_mut_ptr(), out.len() as u32, &mut n, if padded { BCRYPT_BLOCK_PADDING } else { 0 }) };
        if s < 0 {
            return Err(if padded { failed("its padding is wrong: a wrong key, or a damaged segment", s) } else { failed("decrypting", s) });
        }
        out.truncate(n as usize);
        Ok(out)
    }

    /// Test aid: `data` encrypted (with PKCS #7 padding when `padded`) by BCrypt.
    #[cfg(test)]
    pub fn encrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8], padded: bool) -> Vec<u8> {
        let k = Key::new(key).unwrap();
        let mut iv = *iv;
        let mut out = vec![0u8; data.len() + 16];
        let mut n = 0u32;
        // SAFETY: an output buffer a block longer than the input (room for the padding)
        let s = unsafe { BCryptEncrypt(k.key, data.as_ptr(), data.len() as u32, std::ptr::null(), iv.as_mut_ptr(), 16, out.as_mut_ptr(), out.len() as u32, &mut n, if padded { BCRYPT_BLOCK_PADDING } else { 0 }) };
        assert!(s >= 0, "BCryptEncrypt 0x{:08x}", s as u32);
        out.truncate(n as usize);
        out
    }
}
