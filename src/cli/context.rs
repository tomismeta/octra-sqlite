use super::args::TargetArgs;
use super::error::{CliError, CliResult, wallet_error};
use crate::client::{
    Client, ClientBuilder, Config, Database, HttpTransport, NetworkClient, SecretKey, Transport,
    load_config, raw::discover_wallet_path,
};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use zeroize::Zeroizing;

/// Access policy enforced across one-shot SQL, scripts, interactive shell, and dot commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccessPolicy {
    ReadWrite,
    ReadOnly,
}

impl AccessPolicy {
    pub(super) fn from_read_only(read_only: bool) -> Self {
        if read_only {
            Self::ReadOnly
        } else {
            Self::ReadWrite
        }
    }

    pub(super) fn is_read_only(self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

/// CLI execution context owning one lazily constructed RPC transport and cached config metadata.
pub(super) struct CliContext<T: Transport + Clone = HttpTransport> {
    init: fn() -> T,
    transport: OnceLock<T>,
    cached_config: OnceLock<Option<Config>>,
}

impl CliContext<HttpTransport> {
    pub(super) fn http() -> Self {
        Self {
            init: HttpTransport::new,
            transport: OnceLock::new(),
            cached_config: OnceLock::new(),
        }
    }
}

impl<T: Transport + Clone> CliContext<T> {
    fn transport(&self) -> T {
        self.transport.get_or_init(self.init).clone()
    }

    pub(super) fn explorer_base(&self, network: &str) -> Option<String> {
        let config = self.cached_config.get_or_init(|| load_config().ok());
        config
            .as_ref()?
            .explorer_for_network(network)
            .map(|url| url.trim_end_matches('/').to_string())
    }

    pub(super) fn open_database(&self, args: &TargetArgs) -> CliResult<Database<T>> {
        let config = load_config()?;
        self.open_database_with_config(args, config)
    }

    pub(super) fn open_database_with_config(
        &self,
        args: &TargetArgs,
        config: Config,
    ) -> CliResult<Database<T>> {
        let target = resolve_target_string(args, &config).ok_or_else(|| {
            crate::client::Error::with_kind(
                crate::client::ErrorKind::Config,
                "no database supplied and no default database is configured",
            )
        })?;
        let client = self.build_client(args, config)?;
        Ok(client.database(target)?)
    }

    pub(super) fn open_network(
        &self,
        args: &TargetArgs,
        network: &str,
    ) -> CliResult<NetworkClient<T>> {
        let config = load_config()?;
        let client = self.build_client(args, config)?;
        Ok(client.open_network(network)?)
    }

    pub(super) fn build_client(&self, args: &TargetArgs, config: Config) -> CliResult<Client<T>> {
        let mut builder = ClientBuilder::new();
        if let Some(rpc) = args
            .rpc
            .clone()
            .filter(|v| !v.is_empty())
            .or_else(|| non_empty_env("OCTRA_RPC_URL"))
        {
            builder = builder.rpc(rpc);
        }
        if let Some(caller) = args
            .caller
            .clone()
            .filter(|v| !v.is_empty())
            .or_else(|| non_empty_env("OCTRA_CALLER"))
        {
            builder = builder.caller(caller);
        }
        let env_private_key = non_empty_secret_env("OCTRA_PRIVATE_KEY_B64")?;
        if args.wallet.is_some() && env_private_key.is_some() {
            return Err(wallet_error(
                "pass either --wallet PATH or OCTRA_PRIVATE_KEY_B64, not both",
            ));
        }
        if let Some(wallet_path) = args.wallet.as_ref() {
            builder = builder.wallet_file(wallet_path.clone());
        } else if let Some(private_key) = env_private_key {
            let public_key = non_empty_env("OCTRA_PUBLIC_KEY_B64");
            let secret =
                SecretKey::parse_with_public_key(private_key.as_str(), public_key.as_deref())?;
            builder = builder.secret_key(secret);
        } else if let Some(wallet_path) = resolve_wallet_path(args, &config) {
            builder = builder.wallet_file(wallet_path);
        }
        builder = builder.config(config);
        Ok(builder.build_with_transport(self.transport())?)
    }
}

pub(super) fn resolve_wallet_path(args: &TargetArgs, config: &Config) -> Option<PathBuf> {
    args.wallet
        .clone()
        .or_else(|| non_empty_env("OCTRA_WALLET").map(PathBuf::from))
        .or_else(|| config.wallet.as_ref().map(PathBuf::from))
        .or_else(discover_wallet_path)
}

pub(super) fn resolve_target_string(args: &TargetArgs, config: &Config) -> Option<String> {
    args.target
        .clone()
        .filter(|v| !v.is_empty())
        .or_else(|| non_empty_env("OCTRA_SQLITE_DATABASE"))
        .or_else(|| config.default_database.clone().filter(|v| !v.is_empty()))
}

pub(super) fn resolve_caller_hint(
    args: &TargetArgs,
    wallet_path: Option<&Path>,
) -> CliResult<Option<String>> {
    let env_private_key = non_empty_secret_env("OCTRA_PRIVATE_KEY_B64")?;
    if args.wallet.is_some() && env_private_key.is_some() {
        return Err(wallet_error(
            "pass either --wallet PATH or OCTRA_PRIVATE_KEY_B64, not both",
        ));
    }
    if let Some(explicit) = args
        .caller
        .clone()
        .filter(|v| !v.is_empty())
        .or_else(|| non_empty_env("OCTRA_CALLER"))
    {
        return Ok(Some(explicit));
    }
    if let Some(explicit_wallet) = args.wallet.as_deref() {
        return crate::client::raw::wallet_caller(Some(explicit_wallet), None)
            .map_err(CliError::from);
    }
    if let Some(private_key) = env_private_key {
        let public_key = non_empty_env("OCTRA_PUBLIC_KEY_B64");
        let secret =
            SecretKey::parse_with_public_key(private_key.as_str(), public_key.as_deref())?;
        return Ok(Some(secret.address().to_string()));
    }
    crate::client::raw::wallet_caller(wallet_path, None).map_err(CliError::from)
}

pub(super) fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

pub(super) fn non_empty_secret_env(name: &str) -> CliResult<Option<Zeroizing<String>>> {
    match env::var(name) {
        Ok(value) if !value.is_empty() => Ok(Some(Zeroizing::new(value))),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(wallet_error(format!("{name} must be valid UTF-8")))
        }
    }
}
