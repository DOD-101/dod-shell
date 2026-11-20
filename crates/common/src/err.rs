//! See [`enum@Error`]
use thiserror::Error;

/// Custom errors for the shell
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(
    missing_docs,
    reason = "The error macro gives a good description already"
)]
pub enum Error {
    #[error("failed to init WaylandInterface: {0}")]
    WaylandInterfaceFailedInit(String),
    #[error("failed getting the requested osk layout")]
    MissingOskLayout,
    #[error("failed locking the interface for mutating")]
    InterfaceLockTimedOut,
}
