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

    #[error(
        "estimated prompt size {estimated} tokens exceeds the input budget of {limit}; use /compact or shorten the input"
    )]
    ContextBudgetExceeded {
        estimated: usize,
        limit: usize,
        before_first_sample: bool,
    },

    #[error("oldest eligible dialogue does not fit the summary budget; try a new session")]
    CompactInputTooLarge,

    #[error("invalid summary: {0}")]
    InvalidSummary(&'static str),

    #[error("conversation changed before the summary could be saved")]
    StaleSummary,

    #[error("unsupported model {name:?} for provider '{provider}'")]
    UnsupportedModel {
        provider: &'static str,
        name: String,
    },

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

    #[error("invalid parameter schema for tool {name}: {reason}")]
    InvalidToolSchema { name: String, reason: &'static str },

    #[error("unknown tool in session settings: {name}")]
    UnknownConfiguredTool { name: String },

    #[error("tool {name} is unavailable on this operating system")]
    UnsupportedToolPlatform { name: &'static str },

    #[error("the model requested {count} tools in one step (limit {limit})")]
    TooManyToolCalls { count: usize, limit: usize },

    #[error("tool cleanup failed: {0}")]
    ToolCleanup(String),

    #[error("session storage failed: {0}")]
    SessionStorage(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("invalid session data: {0}")]
    SessionData(#[from] serde_json::Error),

    #[error("invalid session settings: {0}")]
    InvalidSessionSettings(&'static str),

    #[error("session {0} was not found")]
    SessionNotFound(crate::SessionId),

    #[error("session {0} has an older ID-only record with no saved history")]
    LegacySession(crate::SessionId),

    #[error("session {0} is already open")]
    SessionInUse(crate::SessionId),

    #[error("session is busy; wait for all rounds to finish before changing settings")]
    SessionBusy,

    #[error("cannot open session workspace {}: {source}", path.display())]
    SessionWorkspace {
        path: std::path::PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("unsupported session database schema version {0}")]
    SessionSchema(i64),

    #[error("invalid session record: {0}")]
    InvalidSessionRecord(&'static str),

    #[error("session state changed on disk")]
    SessionWriteConflict,

    #[error("session storage has stopped accepting writes")]
    SessionStoreClosed,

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
