use crate::round::{RoundId, RoundOutcome};
use crate::tools::ToolMode;

pub enum ClientOp {
    RoundInput { prompt: String },
    Op(Op),
}

pub enum Op {
    Compact,
    SetToolMode { mode: ToolMode },
    Cancel { round_id: RoundId },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolCallOutcome {
    Succeeded,
    Failed,
    Rejected,
    TimedOut,
    Cancelled,
    NotStarted,
}

pub enum Event {
    SessionStopped {
        reason: SessionFailure,
    },
    Queued(RoundId),
    Started(RoundId),
    ToolStarted {
        id: RoundId,
        step: usize,
        call_id: String,
        name: String,
    },
    ToolFinished {
        id: RoundId,
        step: usize,
        call_id: String,
        outcome: ToolCallOutcome,
        text: String,
    },
    Finished {
        id: RoundId,
        outcome: RoundOutcome,
    },
    CancelRejected(RoundId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionFailure {
    #[error("session storage is unavailable")]
    Storage,
    #[error("tool cleanup failed")]
    Cleanup,
}
