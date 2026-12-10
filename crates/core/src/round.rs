use crate::{
    HarnessError, Result,
    context_manager::HistoryItem,
    model::Model,
    sampling::{StepOutcome, run_step},
    session::Session,
    task::{RunningTask, TaskOutput},
    tools::ToolSetup,
};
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
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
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

pub(crate) struct TurnInput {
    pub(crate) prompt: String,
}

pub(crate) struct RoundContext {
    pub(crate) id: RoundId,
    pub(crate) max_steps: usize,
}

pub(crate) async fn run_round(
    session: &Session,
    round: &RoundContext,
    input: TurnInput,
    model: &impl Model,
    tools: &ToolSetup,
) -> Result<Option<TaskOutput>> {
    if !session.record_active_round_history(&round.id, [HistoryItem::User(input.prompt)]) {
        return Ok(None);
    }

    for number in 1..=round.max_steps {
        match run_step(session, &round.id, number, model, tools).await? {
            StepOutcome::Finished(reply) => {
                return Ok(Some(TaskOutput {
                    history: vec![HistoryItem::Assistant(reply.clone())],
                    reply,
                }));
            }
            StepOutcome::Continue => {}
            StepOutcome::Cancelled => return Ok(None),
        }
    }

    Err(HarnessError::StepBudgetExceeded {
        limit: round.max_steps,
    })
}
