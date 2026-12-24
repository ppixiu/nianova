//! Manifest verification boundary (HTTPS + SHA-256 in v1; ready for future signatures).

use crate::{Result, UpdateError};

/// Verifies raw update manifest bytes before they are trusted by the updater.
pub trait ManifestVerifier: Send + Sync {
    fn verify_manifest(&self, raw_json: &[u8]) -> Result<()>;
}

/// Default v1 verifier relying on strict HTTPS host pinning plus exact asset size and SHA-256.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpsSha256Verifier;

impl ManifestVerifier for HttpsSha256Verifier {
    fn verify_manifest(&self, raw_json: &[u8]) -> Result<()> {
        if raw_json.is_empty() {
            return Err(UpdateError::InvalidManifest("更新清单内容为空".into()));
        }
        Ok(())
    }
}

/// Encodes raw digest bytes as lowercase hexadecimal.
pub fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Returns `true` iff `raw` is a 64-character ASCII hexadecimal SHA-256 digest.
pub fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_validation_and_encoding() {
        assert!(is_valid_sha256_hex(&"0123456789abcdef".repeat(4)));
        assert!(is_valid_sha256_hex(&"ABCDEF0123456789".repeat(4)));
        assert!(!is_valid_sha256_hex("short"));
        assert!(!is_valid_sha256_hex(&"g".repeat(64)));
        assert_eq!(hex_encode(&[0x0a, 0xff, 0x00]), "0aff00");
        assert!(HttpsSha256Verifier.verify_manifest(b"{}").is_ok());
        assert!(HttpsSha256Verifier.verify_manifest(b"").is_err());
    }
}
