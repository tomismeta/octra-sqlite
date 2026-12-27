//! Unified SHA-256 and Ed25519 primitives backed by `aws-lc-rs`.
//!
//! Reuses the same FIPS-validated `aws-lc-sys` cryptographic core already linked by
//! `rustls` PQ-TLS so the binary ships a single Ed25519 and SHA-256 implementation.

#[cfg(feature = "cli")]
use aws_lc_rs::digest::Context;
use aws_lc_rs::digest::SHA256;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};

/// Compute raw 32-byte SHA-256 digest.
pub(crate) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Compute lowercase hexadecimal SHA-256 digest.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha256_bytes(bytes))
}

/// Streaming SHA-256 hasher.
#[cfg(feature = "cli")]
pub(crate) struct Sha256Hasher {
    ctx: Context,
}

#[cfg(feature = "cli")]
impl Sha256Hasher {
    pub(crate) fn new() -> Self {
        Self {
            ctx: Context::new(&SHA256),
        }
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.ctx.update(bytes);
    }

    pub(crate) fn finalize_bytes(self) -> [u8; 32] {
        let digest = self.ctx.finish();
        let mut out = [0u8; 32];
        out.copy_from_slice(digest.as_ref());
        out
    }

    pub(crate) fn finalize_hex(self) -> String {
        hex::encode(self.finalize_bytes())
    }
}

/// Derive the RFC 8032 32-byte Ed25519 verifying key from a 32-byte seed.
pub(crate) fn ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    let keypair = Ed25519KeyPair::from_seed_unchecked(seed)
        .expect("32-byte Ed25519 seed is always accepted by aws-lc-rs");
    let mut out = [0u8; 32];
    out.copy_from_slice(keypair.public_key().as_ref());
    out
}

/// Sign `message` with a 32-byte Ed25519 seed using RFC 8032 deterministic signing.
pub(crate) fn ed25519_sign(seed: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let keypair = Ed25519KeyPair::from_seed_unchecked(seed)
        .expect("32-byte Ed25519 seed is always accepted by aws-lc-rs");
    let sig = keypair.sign(message);
    let mut out = [0u8; 64];
    out.copy_from_slice(sig.as_ref());
    out
}

/// Fill 32 bytes from the OS CSPRNG via `aws-lc-rs`.
#[cfg(feature = "cli")]
pub(crate) fn random_bytes_32() -> Result<[u8; 32], &'static str> {
    let mut out = [0u8; 32];
    aws_lc_rs::rand::fill(&mut out).map_err(|_| "OS CSPRNG failed to generate entropy")?;
    Ok(out)
}
