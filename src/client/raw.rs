//! Low-level Octra RPC helpers bound to an explicit [`Client`] or [`Database`] transport.
//!
//! Application code should prefer [`crate::Client`] and [`crate::Database`].
//! Every helper here uses the caller's injected [`Transport`] rather than
//! creating implicit HTTP clients.

use super::{
    database::{Client, Database},
    error::Result,
    transport::Transport,
};
use serde_json::{Value, json};

pub use super::session::resolve_database_target;
pub use super::wallet::{address_from_public_key, discover_wallet_path, wallet_caller};

#[cfg(feature = "cli")]
pub(crate) use super::wallet::{
    WalletMaterial, wallet_file_material, wallet_material_from_private_key,
};

/// Call a Circle view method through the database's injected transport.
pub fn view<T: Transport>(db: &Database<T>, method: &str, params: Vec<Value>) -> Result<Value> {
    db.view_raw(method, params)
}

/// Read raw Octra Circle metadata through the database's injected transport.
pub fn circle_info<T: Transport>(db: &Database<T>) -> Result<Value> {
    db.circle_info_raw()
}

/// Read raw deployed program metadata through the database's injected transport.
pub fn program_info<T: Transport>(db: &Database<T>) -> Result<Value> {
    db.program_info_raw()
}

/// Read deployed Circle bytecode (`code_b64`, `code_hash`, `code_bytes`) via `octra_circleProgram[Auth]`.
pub fn circle_program<T: Transport>(db: &Database<T>) -> Result<Value> {
    db.circle_program_raw()
}

/// Read a transaction by hash through the client's injected transport.
pub fn transaction<T: Transport>(client: &Client<T>, rpc: &str, tx_hash: &str) -> Result<Value> {
    client
        .transport()
        .call(rpc, "octra_transaction", json!([tx_hash]))
}

/// Read transactions involving an address with RPC pagination.
pub fn transactions_by_address<T: Transport>(
    client: &Client<T>,
    rpc: &str,
    address: &str,
    limit: u64,
    offset: u64,
) -> Result<Value> {
    client.transport().call(
        rpc,
        "octra_transactionsByAddress",
        json!([address, limit, offset]),
    )
}

/// Query `octra_runtimeVersion` on an RPC endpoint.
pub fn runtime_version<T: Transport>(client: &Client<T>, rpc: &str) -> Result<Value> {
    client
        .transport()
        .call(rpc, "octra_runtimeVersion", json!([]))
}

/// Query `octra_recommendedFee` for an Octra operation type (for example `circle_call`).
pub fn recommended_fee<T: Transport>(
    client: &Client<T>,
    rpc: &str,
    op_type: &str,
) -> Result<Value> {
    client
        .transport()
        .call(rpc, "octra_recommendedFee", json!([op_type]))
}
