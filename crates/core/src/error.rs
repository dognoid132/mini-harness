use std::io;
use thiserror::Error;
use tokio::{runtime::TryCurrentError, sync::oneshot::error::RecvError, task::JoinError};

pub type Result<T> = std::result::Result<T, HarnessError>;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HarnessError {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("cannot access the Tokio runtime: {0}")]
    Runtime(#[from] TryCurrentError),

    #[error("session is closed")]
    SessionClosed,

    #[error("channel closed before {operation}")]
    SignalLost {
        operation: &'static str,
        #[source]
        source: RecvError,
    },

    #[error("worker did not finish normally: {0}")]
    WorkerJoin(#[from] JoinError),
}
