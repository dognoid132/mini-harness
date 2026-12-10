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

    #[error("round exhausted its sampling budget of {limit} steps")]
    StepBudgetExceeded { limit: usize },

    #[error("set DEEPSEEK_API_KEY to use the DeepSeek model")]
    MissingDeepSeekApiKey,

    #[error("model request timed out")]
    ModelTimeout,

    #[error("model request failed: {0}")]
    ModelTransport(#[source] reqwest::Error),

    #[error("model endpoint returned HTTP {status}")]
    ModelHttp { status: u16 },

    #[error("invalid model response: {0}")]
    InvalidModelResponse(&'static str),

    #[error("model response did not complete: {reason}")]
    ModelFinish { reason: String },

    #[cfg(test)]
    #[error("mock model script has no response for step {step}")]
    ModelScriptExhausted { step: usize },

    #[error("tool already registered: {name}")]
    DuplicateToolName { name: String },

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
