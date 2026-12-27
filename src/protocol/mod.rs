//! Transport-independent formats used between the client and Circle program.
//!
//! Application code normally uses the typed crate-root API. These modules are
//! public for adapters that need to reproduce OSR1 results, OSW1 owner-write
//! intent, `oct://` targets, or canonical Octra transactions exactly.

#[cfg(feature = "cli")]
pub(crate) mod backup_policy;
pub(crate) mod base58;
pub mod budget;
pub mod error;
pub mod osr1;
pub mod osw1;
pub(crate) mod signing_policy;
pub mod sql;
pub(crate) mod submission_policy;
pub mod target;
pub mod tx;
#[cfg(feature = "cli")]
pub(crate) mod upgrade_guard;
