use super::config::home_dir;
use super::error::{Error, ErrorKind, Result};
use crate::crypto::{ed25519_public_key, ed25519_sign, sha256_bytes};
use crate::private_file::read_bounded_secret_string;
use crate::protocol::base58;
use base64::{Engine as _, engine::general_purpose};
use serde::Deserialize;
use std::env;
use std::fmt;
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

const MAX_WALLET_FILE_BYTES: u64 = 128 * 1024;

/// Non-cloneable, zeroizing Ed25519 signing key for Octra transactions and OSW1 intents.
///
/// ```compile_fail
/// fn require_clone<T: Clone>() {}
/// require_clone::<octra_sqlite::client::SecretKey>();
/// ```
pub struct SecretKey {
    seed: [u8; 32],
    public_key: [u8; 32],
    public_key_b64: String,
    address: String,
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretKey")
            .field("address", &self.address)
            .field("public_key_b64", &self.public_key_b64)
            .field("seed", &"<redacted>")
            .finish()
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

impl SecretKey {
    /// Construct a signing key from a raw 32-byte Ed25519 seed.
    pub fn from_bytes(seed: [u8; 32]) -> Self {
        let public_key = ed25519_public_key(&seed);
        let public_key_b64 = general_purpose::STANDARD.encode(public_key);
        let address = address_from_public_key(&public_key);
        Self {
            seed,
            public_key,
            public_key_b64,
            address,
        }
    }

    /// Parse a 32-byte seed or 64-byte keypair from hex or standard base64 text.
    pub fn parse(text: &str) -> Result<Self> {
        let mut seed = seed_from_text(text)?;
        let key = Self::from_bytes(seed);
        seed.zeroize();
        Ok(key)
    }

    /// Parse a signing key and verify an optional supplied public key (base64 or hex).
    pub fn parse_with_public_key(text: &str, public_key: Option<&str>) -> Result<Self> {
        let key = Self::parse(text)?;
        if let Some(expected) = public_key {
            normalized_public_key_b64(expected, &key.public_key)?;
        }
        Ok(key)
    }

    /// Load and validate a plaintext Octra wallet JSON file (normalized or wallet-generator format).
    pub fn from_wallet_file(path: &Path) -> Result<Self> {
        let loaded = load_wallet_resolved(path)?;
        Ok(loaded.secret_key)
    }

    /// Return the derived 32-byte Ed25519 verifying key.
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.public_key
    }

    /// Return the derived verifying key encoded as standard base64.
    pub fn public_key_b64(&self) -> &str {
        &self.public_key_b64
    }

    /// Return the derived verifying key encoded as lowercase hex.
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key)
    }

    /// Return the Octra `oct...` account address derived from the public key.
    pub fn address(&self) -> &str {
        &self.address
    }

    pub(crate) fn sign_bytes(&self, message: &[u8]) -> [u8; 64] {
        ed25519_sign(&self.seed, message)
    }

    pub(crate) fn sign_bytes_b64(&self, message: &[u8]) -> String {
        general_purpose::STANDARD.encode(self.sign_bytes(message))
    }

    pub(crate) fn sign_bytes_hex(&self, message: &[u8]) -> String {
        hex::encode(self.sign_bytes(message))
    }

    #[cfg(feature = "cli")]
    pub(crate) fn seed_b64_zeroizing(&self) -> Zeroizing<String> {
        Zeroizing::new(general_purpose::STANDARD.encode(self.seed))
    }
}

#[derive(Deserialize, Default)]
pub(super) struct WalletFile {
    pub(super) addr: Option<String>,
    pub(super) address: Option<String>,
    pub(super) priv_: Option<String>,
    #[serde(rename = "priv")]
    pub(super) priv_field: Option<String>,
    pub(super) private_key: Option<String>,
    pub(super) private_key_b64: Option<String>,
    pub(super) pub_: Option<String>,
    #[serde(rename = "pub")]
    pub(super) pub_field: Option<String>,
    pub(super) public_key: Option<String>,
    pub(super) public_key_b64: Option<String>,
    pub(super) rpc: Option<String>,
    #[serde(rename = "keyPair")]
    pub(super) key_pair: Option<WalletKeyPair>,
}

impl Drop for WalletFile {
    fn drop(&mut self) {
        zeroize_opt(&mut self.priv_);
        zeroize_opt(&mut self.priv_field);
        zeroize_opt(&mut self.private_key);
        zeroize_opt(&mut self.private_key_b64);
    }
}

#[derive(Deserialize, Default)]
pub(super) struct WalletKeyPair {
    #[serde(rename = "secretKey")]
    pub(super) secret_key: Option<String>,
    #[serde(rename = "publicKey")]
    pub(super) public_key: Option<String>,
}

impl Drop for WalletKeyPair {
    fn drop(&mut self) {
        zeroize_opt(&mut self.secret_key);
    }
}

fn zeroize_opt(slot: &mut Option<String>) {
    if let Some(value) = slot.as_mut() {
        value.zeroize();
    }
}

pub(super) struct LoadedWallet {
    pub(super) secret_key: SecretKey,
    pub(super) rpc: Option<String>,
}

#[derive(PartialEq, Eq)]
#[cfg(feature = "cli")]
pub(crate) struct WalletMaterial {
    pub(crate) address: String,
    pub(crate) private_key_b64: String,
    pub(crate) public_key_b64: String,
}

#[cfg(feature = "cli")]
impl fmt::Debug for WalletMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalletMaterial")
            .field("address", &self.address)
            .field("private_key_b64", &"<redacted>")
            .field("public_key_b64", &self.public_key_b64)
            .finish()
    }
}

#[cfg(feature = "cli")]
impl Drop for WalletMaterial {
    fn drop(&mut self) {
        self.private_key_b64.zeroize();
    }
}

pub(super) fn load_wallet_file(path: &Path) -> Result<WalletFile> {
    let text = read_bounded_secret_string(path, MAX_WALLET_FILE_BYTES).map_err(|error| {
        Error::with_kind(
            ErrorKind::Io,
            format!("reading wallet {}: {error}", path.display()),
        )
    })?;
    serde_json::from_str(text.as_str()).map_err(|error| {
        Error::with_kind(
            ErrorKind::Wallet,
            format!(
                "parsing wallet {}: invalid wallet JSON ({:?} at line {} column {})",
                path.display(),
                error.classify(),
                error.line(),
                error.column()
            ),
        )
    })
}

pub(super) fn load_wallet_resolved(path: &Path) -> Result<LoadedWallet> {
    let mut wallet = load_wallet_file(path)?;
    let mut key_pair = wallet.key_pair.take().unwrap_or_default();
    let supplied_address = first_string(&[wallet.addr.take(), wallet.address.take()]);
    let private_key = Zeroizing::new(
        first_secret_string([
            wallet.priv_field.take(),
            wallet.priv_.take(),
            wallet.private_key.take(),
            wallet.private_key_b64.take(),
            key_pair.secret_key.take(),
        ])
        .ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Wallet,
                format!(
                    "wallet {} is missing private_key_b64/priv or keyPair.secretKey",
                    path.display()
                ),
            )
        })?,
    );
    let supplied_public_key = first_string(&[
        wallet.pub_field.take(),
        wallet.pub_.take(),
        wallet.public_key.take(),
        wallet.public_key_b64.take(),
        key_pair.public_key.take(),
    ]);
    let secret_key =
        SecretKey::parse_with_public_key(private_key.as_str(), supplied_public_key.as_deref())?;
    if let Some(supplied) = supplied_address
        && supplied != secret_key.address()
    {
        return Err(Error::with_kind(
            ErrorKind::Wallet,
            format!(
                "wallet address {} does not match private key-derived address {}",
                supplied,
                secret_key.address()
            ),
        ));
    }
    Ok(LoadedWallet {
        secret_key,
        rpc: wallet.rpc.take().filter(|v| !v.is_empty()),
    })
}

/// Discover the first supported wallet path in the local working directory or `~/.octra`.
pub fn discover_wallet_path() -> Option<PathBuf> {
    wallet_candidates().into_iter().find(|path| path.is_file())
}

/// Resolve or derive the caller address for a wallet file without reading ambient env vars.
pub fn wallet_caller(path: Option<&Path>, caller: Option<&str>) -> Result<Option<String>> {
    if let Some(explicit) = caller.filter(|v| !v.is_empty()) {
        return Ok(Some(explicit.to_string()));
    }
    let Some(path) = path else {
        return Ok(None);
    };
    let loaded = load_wallet_resolved(path)?;
    Ok(Some(loaded.secret_key.address().to_string()))
}

#[cfg(feature = "cli")]
pub(crate) fn wallet_file_material(path: &Path) -> Result<WalletMaterial> {
    let loaded = load_wallet_resolved(path)?;
    Ok(WalletMaterial {
        address: loaded.secret_key.address().to_string(),
        private_key_b64: loaded.secret_key.seed_b64_zeroizing().to_string(),
        public_key_b64: loaded.secret_key.public_key_b64().to_string(),
    })
}

#[cfg(feature = "cli")]
pub(crate) fn wallet_material_from_private_key(
    private_key: &str,
    public_key: Option<String>,
) -> Result<WalletMaterial> {
    let key = SecretKey::parse_with_public_key(private_key, public_key.as_deref())?;
    Ok(WalletMaterial {
        address: key.address().to_string(),
        private_key_b64: key.seed_b64_zeroizing().to_string(),
        public_key_b64: key.public_key_b64().to_string(),
    })
}

fn seed_from_text(text: &str) -> Result<[u8; 32]> {
    let cleaned = clean_key_text(text);
    let mut raw = decode_key_text(cleaned.as_str())
        .ok_or_else(|| Error::with_kind(ErrorKind::Wallet, "private key must be base64 or hex"))?;
    if raw.len() != 32 && raw.len() != 64 {
        raw.zeroize();
        return Err(Error::with_kind(
            ErrorKind::Wallet,
            "private key must decode to a 32-byte seed or 64-byte keypair",
        ));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&raw[..32]);
    let derived_pub = ed25519_public_key(&seed);
    if raw.len() == 64 && raw[32..] != derived_pub {
        seed.zeroize();
        raw.zeroize();
        return Err(Error::with_kind(
            ErrorKind::Wallet,
            "64-byte private key public half does not match seed",
        ));
    }
    raw.zeroize();
    Ok(seed)
}

pub(super) fn normalized_public_key_b64(text: &str, expected: &[u8; 32]) -> Result<String> {
    let cleaned = clean_key_text(text);
    let mut raw = decode_key_text(cleaned.as_str())
        .ok_or_else(|| Error::with_kind(ErrorKind::Wallet, "public key must be base64 or hex"))?;
    if raw.len() != 32 {
        raw.zeroize();
        return Err(Error::with_kind(
            ErrorKind::Wallet,
            "public key must decode to 32 bytes",
        ));
    }
    if raw.as_slice() != expected {
        raw.zeroize();
        return Err(Error::with_kind(
            ErrorKind::Wallet,
            "wallet public key does not match private key",
        ));
    }
    let public_key = general_purpose::STANDARD.encode(&raw);
    raw.zeroize();
    Ok(public_key)
}

fn wallet_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.join("wallet.json"));
        candidates.push(cwd.join(".octra").join("wallet.json"));
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join(".octra").join("wallet.json"));
        candidates.push(home.join(".octra").join("devnet-wallet.json"));
    }
    candidates
}

fn first_string(values: &[Option<String>]) -> Option<String> {
    values
        .iter()
        .find_map(|value| value.as_ref().filter(|v| !v.is_empty()).cloned())
}

fn first_secret_string(values: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let mut selected = None;
    for mut value in values.into_iter().flatten() {
        if value.is_empty() {
            value.zeroize();
            continue;
        }
        if selected.is_none() {
            selected = Some(value);
        } else {
            value.zeroize();
        }
    }
    selected
}

fn clean_key_text(text: &str) -> Zeroizing<String> {
    Zeroizing::new(text.chars().filter(|ch| !ch.is_whitespace()).collect())
}

fn decode_key_text(cleaned: &str) -> Option<Vec<u8>> {
    let looks_hex =
        cleaned.len().is_multiple_of(2) && cleaned.as_bytes().iter().all(|b| b.is_ascii_hexdigit());
    if looks_hex {
        return hex::decode(cleaned).ok();
    }
    general_purpose::STANDARD.decode(cleaned).ok()
}

/// Derive the canonical Octra `oct...` account address from a 32-byte Ed25519 public key.
pub fn address_from_public_key(public_key: &[u8; 32]) -> String {
    let digest = sha256_bytes(public_key);
    let mut encoded = base58::encode(&digest);
    while encoded.len() < 44 {
        encoded.insert(0, '1');
    }
    format!("oct{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_key_text_is_zeroizing() {
        let cleaned: Zeroizing<String> = clean_key_text("AA AA\n");
        assert_eq!(cleaned.as_str(), "AAAA");
    }

    #[test]
    fn secret_key_derives_octra_address_and_redacts_debug() {
        let key = SecretKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
        assert!(key.address().starts_with("oct"));
        assert_eq!(key.address().len(), 47);
        let debug = format!("{key:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("AAAA"));
    }

    #[test]
    fn secret_key_strips_private_key_whitespace() {
        let key =
            SecretKey::parse("AAAA AAAA\nAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
        assert_eq!(key.address().len(), 47);
    }

    #[test]
    fn wallet_file_accepts_wallet_generator_keypair_shape_in_core() {
        let key = SecretKey::from_bytes([7u8; 32]);
        let seed_hex = hex::encode([7u8; 32]);
        let pub_hex = key.public_key_hex();
        let wallet = serde_json::json!({
            "address": key.address(),
            "keyPair": {
                "publicKey": pub_hex.clone(),
                "secretKey": format!("{seed_hex}{pub_hex}"),
            }
        });
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-wallet-generator-core-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, serde_json::to_vec(&wallet).unwrap()).unwrap();
        let loaded = SecretKey::from_wallet_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.address(), key.address());
        assert_eq!(loaded.public_key_b64(), key.public_key_b64());
    }

    #[test]
    fn wallet_file_rejects_mismatched_address() {
        let wallet = serde_json::json!({
            "address": "octWrongAddress1111111111111111111111111111111",
            "private_key_b64": general_purpose::STANDARD.encode([9u8; 32]),
        });
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-wallet-mismatch-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, serde_json::to_vec(&wallet).unwrap()).unwrap();
        let err = SecretKey::from_wallet_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::Wallet);
        assert!(err.to_string().contains("does not match"));
    }
}
