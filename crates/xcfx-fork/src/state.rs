//! Copy-on-write local changes layered over a fixed, read-only remote state.

mod key;
mod overlay;

pub use key::{StateKey, StateValue};
pub use overlay::{ForkStateCandidate, ForkStateVersion, LocalChanges, LocalChangesDiff};
