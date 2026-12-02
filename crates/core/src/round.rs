use crate::task::RunningTask;
use std::{fmt, str::FromStr};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundId(String);

impl RoundId {
    pub(crate) fn new() -> Self {
        Self(Uuid::now_v7().to_string())
    }
}

impl fmt::Display for RoundId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for RoundId {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_owned()))
    }
}

pub enum RoundOutcome {
    Completed(String),
    Cancelled,
    Failed(crate::HarnessError),
}

pub(crate) struct RunningRound {
    pub(crate) task: RunningTask,
    pub(crate) state: RoundState,
}

pub(crate) struct RoundState {
    pub(crate) id: RoundId,
    pub(crate) phase: Phase,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Phase {
    Running,
    Cancelling,
    Finishing,
}
