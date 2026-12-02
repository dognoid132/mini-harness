use crate::round::{RoundId, RoundOutcome};

pub enum ClientOp {
    Ask { prompt: String },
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
