//! Unified state access errors across local MPT and remote Fork backends.

use thiserror::Error;
use xcfx_fork::service::ForkReadError;

/// State access failures across both local MPT and remote Fork backends.
///
/// Unwraps `ForkReadError` values carried through `cfx_statedb::Error` so
/// callers observe one consistent remote-error path regardless of whether
/// a read went through `xcfx_state::State` or a direct version query.
#[derive(Debug, Error)]
pub(crate) enum StateError {
  #[error(transparent)]
  Fork(#[from] ForkReadError),
  #[error(transparent)]
  Backend(cfx_statedb::Error),
}

pub(crate) type StateResult<T> = Result<T, StateError>;

impl From<cfx_statedb::Error> for StateError {
  fn from(error: cfx_statedb::Error) -> Self {
    match error {
      cfx_statedb::Error::Storage(cfx_storage_types::Error::Io(io_err))
        if io_err.get_ref().is_some_and(|e| e.is::<ForkReadError>()) =>
      {
        let fork = io_err
          .into_inner()
          .expect("checked ForkReadError payload")
          .downcast::<ForkReadError>()
          .expect("checked ForkReadError payload");
        Self::Fork(*fork)
      }
      other => Self::Backend(other),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::io;

  use xcfx_fork::service::ForkReadError;

  use super::StateError;

  #[test]
  fn unwraps_fork_read_error_from_statedb_io_wrapper() {
    let wrapped: cfx_statedb::Error =
      cfx_storage_types::Error::Io(io::Error::other(ForkReadError::OfflineUnavailable)).into();
    assert!(matches!(
      StateError::from(wrapped),
      StateError::Fork(ForkReadError::OfflineUnavailable)
    ));
  }

  #[test]
  fn preserves_non_fork_statedb_errors_as_backend() {
    let other_io: cfx_statedb::Error =
      cfx_storage_types::Error::Io(io::Error::other("disk corruption")).into();
    assert!(matches!(StateError::from(other_io), StateError::Backend(_)));

    let decode_err = cfx_statedb::Error::Msg("corrupt account".into());
    assert!(matches!(
      StateError::from(decode_err),
      StateError::Backend(cfx_statedb::Error::Msg(_))
    ));
  }
}
