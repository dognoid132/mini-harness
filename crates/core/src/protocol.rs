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
