use super::config::{Config, bundled_default_config};
use super::database::Client;
use super::error::{Error, ErrorKind, Result};
#[cfg(feature = "http")]
use super::transport::HttpTransport;
use super::transport::Transport;
use super::wallet::{SecretKey, load_wallet_resolved};
use crate::protocol::target::{DatabaseTarget, ReadMode, parse_database_target};
use crate::protocol::tx::NetworkPin;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

pub(crate) const PUBLIC_VIEW_CALLER: &str = "oct11111111111111111111111111111111111111111111";

/// Explicit, non-cloneable builder for constructing a [`Client`].
///
/// `ClientBuilder` never reads environment variables, never discovers wallets
/// from the current working directory, and never reads files from disk unless
/// [`Self::wallet_file`] or [`Client::from_default_config`] is explicitly used.
///
/// ```compile_fail
/// let _ = format!("{:?}", octra_sqlite::Client::builder());
/// ```
///
/// ```compile_fail
/// fn require_clone<T: Clone>() {}
/// require_clone::<octra_sqlite::ClientBuilder>();
/// ```
#[derive(Default)]
pub struct ClientBuilder {
    config: Option<Config>,
    wallet_file: Option<PathBuf>,
    secret_key: Option<SecretKey>,
    rpc: Option<String>,
    caller: Option<String>,
    network: Option<String>,
    network_pin: Option<NetworkPin>,
    expected_db_id: Option<String>,
    read_mode: Option<ReadMode>,
}

impl ClientBuilder {
    /// Start an empty builder using bundled network profiles (`devnet`, `mainnet`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Supply an explicit configuration (for example, loaded via [`crate::client::load_config`]).
    pub fn config(mut self, config: Config) -> Self {
        self.config = Some(config);
        self
    }

    /// Load signing credentials from an explicit wallet JSON file.
    pub fn wallet_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.wallet_file = Some(path.into());
        self
    }

    /// Supply an explicit owned [`SecretKey`] for signed RPC and OSW1 owner writes.
    pub fn secret_key(mut self, key: SecretKey) -> Self {
        self.secret_key = Some(key);
        self
    }

    /// Override the Octra RPC endpoint URL for all databases opened by this client.
    pub fn rpc(mut self, rpc: impl Into<String>) -> Self {
        self.rpc = Some(rpc.into());
        self
    }

    /// Override the caller address (normally derived automatically from the signing key).
    pub fn caller(mut self, caller: impl Into<String>) -> Self {
        self.caller = Some(caller.into());
        self
    }

    /// Override the default network name used for bare Circle IDs.
    pub fn network(mut self, network: impl Into<String>) -> Self {
        self.network = Some(network.into());
        self
    }

    /// Pin an explicit `chain_id` and signing domain for transaction signing.
    pub fn network_pin(mut self, pin: NetworkPin) -> Self {
        self.network_pin = Some(pin);
        self
    }

    /// Pin the expected 32-byte hex OSW1 `db_id` for writes opened by this client.
    ///
    /// When set, `prepare_write` fails closed with `auth_db_id_mismatch` if the
    /// RPC's `auth_info.db_id` disagrees with the pinned database identity.
    pub fn expected_db_id(mut self, db_id: impl Into<String>) -> Self {
        self.expected_db_id = Some(db_id.into());
        self
    }

    /// Override the default read mode for databases without an explicit URI `read_mode`.
    pub fn read_mode(mut self, read_mode: ReadMode) -> Self {
        self.read_mode = Some(read_mode);
        self
    }

    /// Build a [`Client`] backed by the default hardened [`HttpTransport`].
    #[cfg(feature = "http")]
    pub fn build(self) -> Result<Client<HttpTransport>> {
        self.build_with_transport(HttpTransport::new())
    }

    /// Build a [`Client`] backed by a caller-supplied [`Transport`].
    pub fn build_with_transport<T: Transport>(self, transport: T) -> Result<Client<T>> {
        let state = self.into_client_state()?;
        Ok(Client::from_parts(state, Arc::new(transport)))
    }

    pub(crate) fn into_client_state(self) -> Result<ClientState> {
        let mut config = match self.config {
            Some(config) => config,
            None => bundled_default_config()?,
        };
        if let Some(network) = self.network.filter(|v| !v.is_empty()) {
            config.network = Some(network);
        }
        let rpc_override = self.rpc.filter(|v| !v.is_empty());
        let explicit_caller = self.caller.filter(|v| !v.is_empty());
        let mut wallet_path = self.wallet_file;
        let mut wallet_rpc = None;
        let mut wallet_load_error = None;
        let signer = match self.secret_key {
            Some(key) => {
                if let Some(caller) = explicit_caller.as_deref()
                    && caller != key.address()
                {
                    return Err(Error::with_kind(
                        ErrorKind::Wallet,
                        format!(
                            "explicit caller {} does not match signing key address {}",
                            caller,
                            key.address()
                        ),
                    ));
                }
                Some(Arc::new(key))
            }
            None => match wallet_path.as_deref() {
                Some(path) => match load_wallet_resolved(path) {
                    Ok(loaded) => {
                        if let Some(caller) = explicit_caller.as_deref()
                            && caller != loaded.secret_key.address()
                        {
                            return Err(Error::with_kind(
                                ErrorKind::Wallet,
                                format!(
                                    "explicit caller {} does not match wallet address {}",
                                    caller,
                                    loaded.secret_key.address()
                                ),
                            ));
                        }
                        wallet_rpc = loaded.rpc;
                        Some(Arc::new(loaded.secret_key))
                    }
                    Err(error) => {
                        wallet_load_error = Some(error.to_string());
                        None
                    }
                },
                None => {
                    wallet_path = None;
                    None
                }
            },
        };
        let expected_db_id_override = match self.expected_db_id {
            Some(raw) => {
                let trimmed = raw.trim();
                let decoded = hex::decode(trimmed).map_err(|_| {
                    Error::with_kind(
                        ErrorKind::Config,
                        "expected_db_id must be a 64-character hex string",
                    )
                })?;
                if decoded.len() != 32 {
                    return Err(Error::with_kind(
                        ErrorKind::Config,
                        "expected_db_id must be a 64-character hex string (32 bytes)",
                    ));
                }
                Some(hex::encode(decoded))
            }
            None => None,
        };
        let _ = &wallet_path;
        Ok(ClientState {
            config: Arc::new(config),
            network_pin_override: self.network_pin,
            expected_db_id_override,
            #[cfg(any(feature = "cli", test))]
            wallet_path,
            wallet_load_error,
            wallet_rpc,
            rpc_override,
            explicit_caller,
            read_mode_override: self.read_mode,
            signer,
        })
    }
}

#[derive(Clone)]
pub(crate) struct ClientState {
    pub(crate) config: Arc<Config>,
    pub(crate) network_pin_override: Option<NetworkPin>,
    pub(crate) expected_db_id_override: Option<String>,
    #[cfg(any(feature = "cli", test))]
    pub(crate) wallet_path: Option<PathBuf>,
    pub(crate) wallet_load_error: Option<String>,
    pub(crate) wallet_rpc: Option<String>,
    pub(crate) rpc_override: Option<String>,
    pub(crate) explicit_caller: Option<String>,
    pub(crate) read_mode_override: Option<ReadMode>,
    pub(crate) signer: Option<Arc<SecretKey>>,
}

impl ClientState {
    #[cfg(any(feature = "http", test))]
    pub(crate) fn bundled_default() -> Self {
        let config = bundled_default_config().unwrap_or_default();
        Self {
            config: Arc::new(config),
            network_pin_override: None,
            expected_db_id_override: None,
            #[cfg(any(feature = "cli", test))]
            wallet_path: None,
            wallet_load_error: None,
            wallet_rpc: None,
            rpc_override: None,
            explicit_caller: None,
            read_mode_override: None,
            signer: None,
        }
    }

    pub(crate) fn open_session(&self, target_spec: &str) -> Result<Session> {
        let mut target = resolve_database_target(target_spec, &self.config)?;
        if let Some(read_mode) = self.read_mode_override
            && !target_spec.contains("read_mode=")
        {
            target.read_mode = read_mode;
        }
        self.session_for_target(target)
    }

    pub(crate) fn session_for_target(&self, mut target: DatabaseTarget) -> Result<Session> {
        #[cfg(feature = "cli")]
        let rpc_is_override = self.rpc_override.is_some();
        if let Some(rpc) = self.rpc_override.as_ref() {
            target.rpc = rpc.clone();
        }
        if !target.read_mode.allows_unsigned_read() {
            if let Some(error) = &self.wallet_load_error {
                return Err(Error::with_kind(ErrorKind::Wallet, error.clone()));
            }
            if self.signer.is_none() {
                return Err(Error::with_kind(
                    ErrorKind::Wallet,
                    "wallet signing key is required for sealed reads and writes",
                ));
            }
        }
        let rpc = choose_session_rpc(
            self.rpc_override.clone(),
            Some(target.rpc.clone()),
            self.config.rpc.clone(),
            self.wallet_rpc.clone(),
        )
        .ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Config,
                "RPC URL is required; configure a network or pass an explicit RPC override",
            )
        })?;
        let caller = self
            .signer
            .as_deref()
            .map(|key| key.address().to_string())
            .or_else(|| self.explicit_caller.clone())
            .unwrap_or_else(|| PUBLIC_VIEW_CALLER.to_string());
        let network_pin = resolve_network_pin(
            &target.network,
            self.network_pin_override.as_ref(),
            &self.config,
        )?;
        let expected_db_id = self
            .expected_db_id_override
            .clone()
            .or_else(|| pinned_db_id_for_target(&self.config, &target));
        Ok(Session {
            target,
            #[cfg(feature = "cli")]
            wallet_path: self.wallet_path.clone(),
            wallet_load_error: self.wallet_load_error.clone(),
            rpc,
            #[cfg(feature = "cli")]
            rpc_override: rpc_is_override,
            caller,
            signer: self.signer.clone(),
            network_pin,
            expected_db_id,
            resolved_read_mode: Arc::new(OnceLock::new()),
            #[cfg(any(feature = "cli", test))]
            config: Arc::clone(&self.config),
        })
    }

    #[cfg(any(feature = "cli", test))]
    pub(crate) fn open_network(&self, network: &str) -> Result<NetworkSession> {
        if let Some(error) = &self.wallet_load_error {
            return Err(Error::with_kind(ErrorKind::Wallet, error.clone()));
        }
        let signer = self.signer.clone().ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Wallet,
                "wallet signing key is required for network operations",
            )
        })?;
        let target_rpc = self.config.rpc_for_network(network);
        let rpc = choose_session_rpc(
            self.rpc_override.clone(),
            target_rpc,
            self.config.rpc.clone(),
            self.wallet_rpc.clone(),
        )
        .ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Config,
                format!("RPC URL is required for network {network}"),
            )
        })?;
        let caller = signer.address().to_string();
        let network_pin = resolve_network_pin(
            network,
            self.network_pin_override.as_ref(),
            &self.config,
        )?;
        Ok(NetworkSession {
            network: network.to_string(),
            rpc,
            caller,
            signer,
            network_pin,
            #[cfg(feature = "cli")]
            config: Arc::clone(&self.config),
        })
    }
}

fn reserved_builtin_network_pin(network: &str) -> Option<NetworkPin> {
    match network {
        "mainnet" => Some(NetworkPin::mainnet()),
        "devnet" => Some(NetworkPin::devnet()),
        _ => None,
    }
}

fn ensure_pin_compatible_with_reserved_network(network: &str, pin: &NetworkPin) -> Result<()> {
    if let Some(builtin) = reserved_builtin_network_pin(network)
        && pin != &builtin
    {
        return Err(Error::with_code_and_details(
            ErrorKind::Config,
            "network_profile_mismatch",
            format!(
                "built-in network '{network}' pin cannot be overridden to chain_id='{}' domain='{}'; expected chain_id='{}' domain='{}' (use a custom network name for non-standard pins)",
                pin.chain_id(),
                pin.signing_domain(),
                builtin.chain_id(),
                builtin.signing_domain(),
            ),
            [
                ("network", serde_json::Value::String(network.to_string())),
                (
                    "expected_chain_id",
                    serde_json::Value::String(builtin.chain_id().to_string()),
                ),
                (
                    "expected_domain",
                    serde_json::Value::String(builtin.signing_domain().to_string()),
                ),
                (
                    "next",
                    serde_json::Value::String("inspect_status".to_string()),
                ),
            ],
        ));
    }
    Ok(())
}

fn resolve_network_pin(
    network: &str,
    explicit: Option<&NetworkPin>,
    config: &Config,
) -> Result<Option<NetworkPin>> {
    if let Some(pin) = explicit {
        ensure_pin_compatible_with_reserved_network(network, pin)?;
        return Ok(Some(pin.clone()));
    }
    if let Some((chain_id, signing_domain)) = config.network_pin(network) {
        let pin = NetworkPin::new(chain_id, signing_domain)
            .map_err(|error| Error::with_kind(ErrorKind::Config, error.to_string()))?;
        ensure_pin_compatible_with_reserved_network(network, &pin)?;
        return Ok(Some(pin));
    }
    Ok(reserved_builtin_network_pin(network))
}

fn pinned_db_id_for_target(config: &Config, target: &DatabaseTarget) -> Option<String> {
    config
        .database_metadata
        .values()
        .find(|meta| {
            meta.network == target.network
                && meta.circle == target.circle
                && !meta.db_id.trim().is_empty()
        })
        .map(|meta| meta.db_id.trim().to_string())
}

/// Internal network-scoped session without a Circle ID (used for `deploy_circle` and account queries).
#[cfg(any(feature = "cli", test))]
#[derive(Clone)]
pub(crate) struct NetworkSession {
    network: String,
    rpc: String,
    caller: String,
    signer: Arc<SecretKey>,
    network_pin: Option<NetworkPin>,
    #[cfg(feature = "cli")]
    config: Arc<Config>,
}

#[cfg(any(feature = "cli", test))]
impl NetworkSession {
    pub(crate) fn rpc(&self) -> &str {
        &self.rpc
    }

    pub(crate) fn caller(&self) -> &str {
        &self.caller
    }

    pub(crate) fn public_key_b64(&self) -> &str {
        self.signer.public_key_b64()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn intent_public_key(&self) -> [u8; 32] {
        self.signer.public_key_bytes()
    }

    pub(crate) fn require_network_pin(&self) -> Result<&NetworkPin> {
        self.network_pin.as_ref().ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Config,
                format!(
                    "network '{}' has no pinned chain_id; configure chain_id in config or ClientBuilder::network_pin",
                    self.network
                ),
            )
        })
    }

    pub(crate) fn sign_transaction_bytes_b64(&self, message: &[u8]) -> String {
        self.signer.sign_bytes_b64(message)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn to_circle_session(
        &self,
        circle: String,
        read_mode: ReadMode,
        explicit_db_id: Option<String>,
    ) -> Session {
        let raw = format!("oct://{}/{circle}", self.network);
        let target = DatabaseTarget {
            raw,
            network: self.network.clone(),
            circle,
            rpc: self.rpc.clone(),
            read_mode,
        };
        let expected_db_id = explicit_db_id.or_else(|| pinned_db_id_for_target(&self.config, &target));
        Session {
            target,
            wallet_path: None,
            wallet_load_error: None,
            rpc: self.rpc.clone(),
            rpc_override: true,
            caller: self.caller.clone(),
            signer: Some(Arc::clone(&self.signer)),
            network_pin: self.network_pin.clone(),
            expected_db_id,
            resolved_read_mode: Arc::new(OnceLock::new()),
            config: Arc::clone(&self.config),
        }
    }
}

/// Internal resolved Octra database session owned by [`crate::Database`].
#[derive(Clone)]
pub(crate) struct Session {
    target: DatabaseTarget,
    #[cfg(feature = "cli")]
    wallet_path: Option<PathBuf>,
    wallet_load_error: Option<String>,
    rpc: String,
    #[cfg(feature = "cli")]
    rpc_override: bool,
    caller: String,
    signer: Option<Arc<SecretKey>>,
    network_pin: Option<NetworkPin>,
    expected_db_id: Option<String>,
    resolved_read_mode: Arc<OnceLock<ReadMode>>,
    #[cfg(any(feature = "cli", test))]
    config: Arc<Config>,
}

impl Session {
    pub(crate) fn target(&self) -> &DatabaseTarget {
        &self.target
    }

    pub(crate) fn cached_read_mode(&self) -> Option<ReadMode> {
        self.resolved_read_mode.get().copied()
    }

    pub(crate) fn cache_read_mode(&self, mode: ReadMode) {
        let _ = self.resolved_read_mode.set(mode);
    }

    #[cfg(any(feature = "cli", test))]
    pub(crate) fn wallet_load_error(&self) -> Option<&str> {
        self.wallet_load_error.as_deref()
    }

    pub(crate) fn rpc(&self) -> &str {
        &self.rpc
    }

    pub(crate) fn caller(&self) -> &str {
        &self.caller
    }

    pub(crate) fn expected_db_id(&self) -> Option<&str> {
        self.expected_db_id.as_deref()
    }

    #[cfg(feature = "cli")]
    pub(crate) fn network_pin(&self) -> Option<&NetworkPin> {
        self.network_pin.as_ref()
    }

    pub(crate) fn require_network_pin(&self) -> Result<&NetworkPin> {
        self.network_pin.as_ref().ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Config,
                format!(
                    "network '{}' has no pinned chain_id; configure chain_id in config or ClientBuilder::network_pin",
                    self.target.network
                ),
            )
        })
    }

    pub(crate) fn public_key_b64(&self) -> Result<&str> {
        Ok(self.signer()?.public_key_b64())
    }

    #[cfg(feature = "cli")]
    pub(crate) fn open_database(&self, target_spec: &str) -> Result<Session> {
        let mut target = resolve_database_target(target_spec, &self.config)?;
        if target.rpc.is_empty() {
            target.rpc = self.rpc.clone();
        }
        let rpc = open_database_rpc(&self.rpc, self.rpc_override, Some(target.rpc.clone()));
        let network_pin = resolve_network_pin(&target.network, None, &self.config)?;
        let expected_db_id = pinned_db_id_for_target(&self.config, &target);
        Ok(Session {
            rpc,
            target,
            wallet_path: self.wallet_path.clone(),
            wallet_load_error: self.wallet_load_error.clone(),
            rpc_override: self.rpc_override,
            caller: self.caller.clone(),
            signer: self.signer.clone(),
            network_pin,
            expected_db_id,
            resolved_read_mode: Arc::new(OnceLock::new()),
            config: Arc::clone(&self.config),
        })
    }

    pub(crate) fn intent_public_key(&self) -> Result<[u8; 32]> {
        Ok(self.signer()?.public_key_bytes())
    }

    pub(crate) fn sign_view_auth_b64(&self, message: &str) -> Result<String> {
        Ok(self.signer()?.sign_bytes_b64(message.as_bytes()))
    }

    pub(crate) fn sign_program_info_b64(&self, message: &str) -> Result<String> {
        Ok(self.signer()?.sign_bytes_b64(message.as_bytes()))
    }

    pub(crate) fn sign_transaction_bytes_b64(&self, message: &[u8]) -> Result<String> {
        Ok(self.signer()?.sign_bytes_b64(message))
    }

    pub(crate) fn sign_owner_write_hex(&self, message: &[u8]) -> Result<String> {
        Ok(self.signer()?.sign_bytes_hex(message))
    }

    fn signer(&self) -> Result<&SecretKey> {
        if let Some(error) = &self.wallet_load_error {
            return Err(Error::with_kind(
                ErrorKind::Wallet,
                format!(
                    "wallet failed to load; public reads can continue without it, but signed operations require a valid wallet: {error}"
                ),
            ));
        }
        self.signer.as_deref().ok_or_else(|| {
            Error::with_kind(
                ErrorKind::Wallet,
                "wallet private key is required for signed Octra operations",
            )
        })
    }
}

/// Resolve a saved name, Circle ID, or `oct://` URI into a database target.
pub fn resolve_database_target(value: &str, config: &Config) -> Result<DatabaseTarget> {
    let mut seen = BTreeSet::new();
    let mut chain = Vec::new();
    resolve_database_target_inner(value, config, &mut seen, &mut chain)
}

fn resolve_database_target_inner(
    value: &str,
    config: &Config,
    seen: &mut BTreeSet<String>,
    chain: &mut Vec<String>,
) -> Result<DatabaseTarget> {
    if !value.starts_with("oct://")
        && let Some(database) = config.databases.get(value)
    {
        if !seen.insert(value.to_string()) {
            chain.push(value.to_string());
            return Err(Error::with_kind(
                ErrorKind::Config,
                format!("cyclic database alias: {}", chain.join(" -> ")),
            ));
        }
        chain.push(value.to_string());
        let mut target = resolve_database_target_inner(database, config, seen, chain)?;
        chain.pop();
        seen.remove(value);
        apply_target_metadata(value, config, &mut target);
        return Ok(target);
    }
    let mut target = parse_database_target(value, config.network.as_deref(), None)
        .map_err(|error| Error::with_code(ErrorKind::Config, "target_error", error.to_string()))?;
    if target.rpc.is_empty() {
        target.rpc = config.rpc_for_network(&target.network).unwrap_or_default();
    }
    apply_target_metadata(value, config, &mut target);
    Ok(target)
}

fn apply_target_metadata(requested: &str, config: &Config, target: &mut DatabaseTarget) {
    if target.read_mode == ReadMode::Auto
        && let Some(metadata) = config.metadata_for_target(requested, target)
    {
        target.read_mode = metadata.read_mode;
    }
}

fn first_string(values: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    values
        .into_iter()
        .find_map(|value| value.filter(|v| !v.is_empty()))
}

#[cfg(any(feature = "cli", test))]
fn open_database_rpc(current_rpc: &str, rpc_override: bool, target_rpc: Option<String>) -> String {
    if rpc_override {
        return current_rpc.to_string();
    }
    first_string([target_rpc, Some(current_rpc.to_string())]).unwrap()
}

fn choose_session_rpc(
    explicit_rpc: Option<String>,
    target_rpc: Option<String>,
    config_rpc: Option<String>,
    wallet_rpc: Option<String>,
) -> Option<String> {
    first_string([explicit_rpc, target_rpc, config_rpc, wallet_rpc])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_network_rpc_wins_over_wallet_rpc() {
        assert_eq!(
            choose_session_rpc(
                None,
                Some("https://devnet.octrascan.io/rpc".to_string()),
                Some("https://config.example/rpc".to_string()),
                Some("http://wallet.example/rpc".to_string()),
            )
            .as_deref(),
            Some("https://devnet.octrascan.io/rpc")
        );
    }

    #[test]
    fn explicit_rpc_wins_over_target_network_rpc() {
        assert_eq!(
            choose_session_rpc(
                Some("https://override.example/rpc".to_string()),
                Some("https://devnet.octrascan.io/rpc".to_string()),
                Some("https://config.example/rpc".to_string()),
                Some("http://wallet.example/rpc".to_string()),
            )
            .as_deref(),
            Some("https://override.example/rpc")
        );
    }

    #[test]
    fn wallet_rpc_is_only_a_fallback() {
        assert_eq!(
            choose_session_rpc(
                None,
                Some(String::new()),
                None,
                Some("http://wallet.example/rpc".to_string()),
            )
            .as_deref(),
            Some("http://wallet.example/rpc")
        );
    }

    #[test]
    fn open_database_rpc_uses_target_network_unless_rpc_was_explicit() {
        assert_eq!(
            open_database_rpc(
                "https://devnet.octrascan.io/rpc",
                false,
                Some("https://octra.network/rpc".to_string()),
            ),
            "https://octra.network/rpc"
        );
        assert_eq!(
            open_database_rpc(
                "http://127.0.0.1:8080/rpc",
                true,
                Some("https://octra.network/rpc".to_string()),
            ),
            "http://127.0.0.1:8080/rpc"
        );
    }

    #[test]
    fn resolve_database_target_follows_aliases() {
        let mut config = Config {
            network: Some("devnet".to_string()),
            ..Config::default()
        };
        config.databases.insert("a".to_string(), "b".to_string());
        config
            .databases
            .insert("b".to_string(), "oct://devnet/octABC".to_string());
        let target = resolve_database_target("a", &config).unwrap();
        assert_eq!(target.circle, "octABC");
    }

    #[test]
    fn explicit_uri_read_mode_wins_over_saved_metadata() {
        let mut config = Config::default();
        config.database_metadata.insert(
            "database".to_string(),
            super::super::config::DatabaseMetadata {
                uri: "oct://devnet/octABC".to_string(),
                network: "devnet".to_string(),
                circle: "octABC".to_string(),
                read_mode: ReadMode::Sealed,
                ..super::super::config::DatabaseMetadata::default()
            },
        );
        let target =
            resolve_database_target("oct://devnet/octABC?read_mode=public", &config).unwrap();
        assert_eq!(target.read_mode, ReadMode::Public);
    }

    #[test]
    fn resolve_database_target_rejects_self_and_multi_alias_cycles() {
        let mut config = Config::default();
        config.databases.insert("a".to_string(), "a".to_string());
        let error = resolve_database_target("a", &config).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Config);
        assert!(error.to_string().contains("a -> a"));

        config.databases.insert("a".to_string(), "b".to_string());
        config.databases.insert("b".to_string(), "a".to_string());
        let error = resolve_database_target("a", &config).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Config);
        assert!(error.to_string().contains("a -> b -> a"));
    }

    #[test]
    fn explicit_caller_mismatch_with_secret_key_fails_closed() {
        let key = SecretKey::from_bytes([1u8; 32]);
        let err = ClientBuilder::new()
            .secret_key(key)
            .caller("octWrongCaller")
            .into_client_state()
            .err()
            .expect("mismatched caller should fail");
        assert_eq!(err.kind(), ErrorKind::Wallet);
    }

    #[test]
    fn public_read_preserves_wallet_load_error_for_signed_operations() {
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-invalid-wallet-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, "{").unwrap();
        let state = ClientBuilder::new()
            .wallet_file(&path)
            .rpc("mock://rpc")
            .into_client_state()
            .unwrap();
        let _ = std::fs::remove_file(&path);
        let session = state
            .open_session("oct://devnet/octABC?read_mode=public")
            .unwrap();
        assert!(
            session
                .wallet_load_error()
                .is_some_and(|error| error.contains("parsing wallet"))
        );
        let error = session.intent_public_key().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Wallet);
        assert!(error.to_string().contains("wallet failed to load"));
        assert!(error.to_string().contains("parsing wallet"));
    }

    #[test]
    fn client_default_reads_no_env_and_no_disk_config() {
        let state = ClientState::bundled_default();
        assert!(state.wallet_path.is_none());
        assert!(state.signer.is_none());
        let session = state
            .open_session("oct://devnet/octABC?read_mode=public")
            .unwrap();
        assert_eq!(session.rpc(), "https://devnet.octrascan.io/rpc");
        assert_eq!(
            session.config.network_pin(&session.target.network),
            Some((
                "octra-devnet-9871-cluster".to_string(),
                "octra-devnet-9871-cluster".to_string()
            ))
        );
    }

    #[test]
    fn reserved_builtin_network_names_reject_conflicting_pins() {
        let mut config = Config::default();
        config.networks.insert(
            "mainnet".to_string(),
            crate::client::NetworkConfig {
                rpc: Some("https://mainnet.octra.org/rpc".to_string()),
                explorer: None,
                chain_id: Some("octra-devnet-9871-cluster".to_string()),
                signing_domain: Some("octra-devnet-9871-cluster".to_string()),
            },
        );
        let err = resolve_network_pin("mainnet", None, &config).unwrap_err();
        assert_eq!(err.code(), Some("network_profile_mismatch"));

        let err2 = resolve_network_pin(
            "mainnet",
            Some(&NetworkPin::devnet()),
            &Config::default(),
        )
        .unwrap_err();
        assert_eq!(err2.code(), Some("network_profile_mismatch"));

        // Custom network names still allow explicit pins.
        let custom_pin = NetworkPin::new("custom-net", "custom-domain").unwrap();
        let resolved =
            resolve_network_pin("custom", Some(&custom_pin), &Config::default()).unwrap();
        assert_eq!(resolved, Some(custom_pin));
    }

    #[test]
    fn builder_expected_db_id_validates_hex_and_pins_session() {
        let invalid = ClientBuilder::new()
            .expected_db_id("not-hex")
            .into_client_state()
            .err()
            .expect("invalid expected_db_id must fail");
        assert_eq!(invalid.kind(), ErrorKind::Config);

        let pinned = "AA".repeat(32);
        let state = ClientBuilder::new()
            .expected_db_id(&pinned)
            .into_client_state()
            .unwrap();
        let session = state
            .open_session("oct://devnet/octABC?read_mode=public")
            .unwrap();
        assert_eq!(session.expected_db_id(), Some("aa".repeat(32).as_str()));
    }

    #[test]
    fn explicit_uri_bypasses_uri_shaped_alias_and_ignores_mismatched_metadata() {
        let mut config = Config::default();
        config
            .databases
            .insert("oct://devnet/octA".to_string(), "oct://devnet/octB".to_string());
        config
            .databases
            .insert("art".to_string(), "oct://devnet/octNEW".to_string());
        config.database_metadata.insert(
            "art".to_string(),
            crate::client::DatabaseMetadata {
                uri: "oct://devnet/octOLD".to_string(),
                network: "devnet".to_string(),
                circle: "octOLD".to_string(),
                read_mode: ReadMode::Public,
                ..crate::client::DatabaseMetadata::default()
            },
        );
        let direct = resolve_database_target("oct://devnet/octA", &config).unwrap();
        assert_eq!(direct.circle, "octA");
        let retargeted = resolve_database_target("art", &config).unwrap();
        assert_eq!(retargeted.circle, "octNEW");
        assert_eq!(
            retargeted.read_mode,
            ReadMode::Auto,
            "stale public metadata for octOLD must not leak onto octNEW"
        );
    }
}
