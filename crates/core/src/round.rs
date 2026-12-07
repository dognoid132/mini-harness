use crate::{
    HarnessError, Result,
    context_manager::{HistoryItem, ToolCall},
    model::{Model, ModelResponse, ToolDefinition},
    sampling::{StepContext, sample_step},
    session::Session,
    task::{RunningTask, TaskOutput},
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
) -> Result<Option<TaskOutput>> {
    if !session.record_active_round_history(&round.id, [HistoryItem::User(input.prompt)]) {
        return Ok(None);
    }

    let tools = vec![ToolDefinition {
        name: "echo".to_owned(),
        description: "Return the provided text unchanged.".to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
        }),
    }];
    for number in 1..=round.max_steps {
        let step = StepContext {
            number,
            history: session.history_snapshot(),
            tools: tools.clone(),
        };
        match sample_step(model, step).await? {
            ModelResponse::FinalText(reply) => {
                return Ok(Some(TaskOutput {
                    history: vec![HistoryItem::Assistant(reply.clone())],
                    reply,
                }));
            }
            ModelResponse::ToolCall(call) => {
                let result = run_mock_tool(&call);
                if !session
                    .record_active_round_history(&round.id, [HistoryItem::ToolCall(call), result])
                {
                    return Ok(None);
                }
            }
        }
    }

    Err(HarnessError::StepBudgetExceeded {
        limit: round.max_steps,
    })
}

fn run_mock_tool(call: &ToolCall) -> HistoryItem {
    let (text, is_error) = match call.name.as_str() {
        "echo" => match serde_json::from_str::<EchoArguments>(&call.arguments) {
            Ok(args) => (args.text, false),
            Err(_) => (
                "echo expects a JSON object with a string text field".to_owned(),
                true,
            ),
        },
        name => (format!("unknown tool: {name}"), true),
    };
    HistoryItem::ToolResult {
        call_id: call.id.clone(),
        text,
        is_error,
    }
}

#[derive(serde::Deserialize)]
struct EchoArguments {
    text: String,
}
