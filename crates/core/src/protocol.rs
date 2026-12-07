use crate::round::{RoundId, RoundOutcome};

pub enum ClientOp {
    RoundInput { prompt: String },
    Op(Op),
}

pub enum Op {
    Compact,
    Cancel { round_id: RoundId },
    Shutdown,
}

pub enum Event {
    Queued(RoundId),
    Started(RoundId),
    Finished { id: RoundId, outcome: RoundOutcome },
    CancelRejected(RoundId),
}
