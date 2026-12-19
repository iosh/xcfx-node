//! In-memory representations used by Conflux state handling.

pub(crate) mod balance;
pub(crate) mod delta_mpt;
mod error;
pub(crate) mod mpt_state;
pub(crate) mod native_query;
mod query;
pub(crate) mod snapshot_mpt;
#[cfg(test)]
pub(crate) mod state_proof;
pub(crate) mod state_version;

pub(crate) use error::{StateError, StateResult};

#[cfg(test)]
pub(crate) mod execution_tests;
#[cfg(test)]
mod fork_state_tests;
