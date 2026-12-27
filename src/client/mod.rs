//! Advanced client configuration, transport, and signing building blocks.
//!
//! Most applications should begin with [`crate::Client`] and
//! [`crate::Database`]. This module exposes [`ClientBuilder`], [`SecretKey`],
//! [`NetworkPin`], custom transports, local config, and the consuming
//! prepare/sign/submit write lifecycle. Low-level transport-bound RPC helpers
//! live in [`raw`].

mod config;
mod database;
mod error;
pub mod raw;
mod results;
mod rpc;
mod session;
mod transport;
mod wallet;
mod write;

pub use crate::protocol::budget::{FeeQuote, Ou};
pub use crate::protocol::osr1::SqlValue;
pub use crate::protocol::tx::{NetworkPin, RuntimeVersion, TxSigningMode};
pub use config::{Config, DatabaseMetadata, NetworkConfig, config_path, load_config, write_config};
#[cfg(feature = "cli")]
pub(crate) use database::NetworkClient;
pub use database::{Client, Database};
pub use error::{Error, ErrorKind, Result};
#[cfg(feature = "cli")]
pub(crate) use results::{ensure_receipt_success, verify_owner_authority, verify_receipt_circle};
pub use results::{
    AuthInfo, ExecuteResult, FromSql, ProgramInfo, QueryResult, Row, StorageInfo,
    SubmittedTransaction,
};
#[cfg(feature = "cli")]
pub(crate) use rpc::{circle_info_allows_unsigned_read, validate_supported_privacy_class};
pub use session::ClientBuilder;
pub use transport::Transport;
#[cfg(feature = "http")]
pub use transport::{DestinationPolicy, HttpTransport, RpcTraceMode};
#[cfg(feature = "cli")]
pub(crate) use transport::redact_rpc_url;
pub use wallet::SecretKey;
pub use write::{PreparedOwnerWrite, PreparedWrite, SignedWrite};
