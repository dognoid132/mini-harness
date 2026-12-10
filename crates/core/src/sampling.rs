use std::sync::Arc;

use crate::{
    Result,
    context_manager::HistoryItem,
    model::{Model, ModelResponse, Prompt},
    round::RoundId,
    session::Session,
    tools::{ToolRouter, ToolSetup},
};

struct StepContext<'a> {
    number: usize,
    history: Arc<Vec<HistoryItem>>,
    router: ToolRouter<'a>,
}

pub(crate) enum StepOutcome {
    Finished(String),
    Continue,
    Cancelled,
}

pub(crate) async fn run_step(
    session: &Session,
    round_id: &RoundId,
    number: usize,
    model: &impl Model,
    tools: &ToolSetup,
) -> Result<StepOutcome> {
    let context = StepContext {
        number,
        history: session.history_snapshot(),
        router: tools.build_router(),
    };
    let response = model
        .generate(Prompt {
            history: context.history,
            step: context.number,
            tools: context.router.definitions(),
        })
        .await?;

    let call = match response {
        ModelResponse::FinalText(reply) => return Ok(StepOutcome::Finished(reply)),
        ModelResponse::ToolCall(call) => call,
    };

    let output = context.router.execute(&call).await;
    let result = HistoryItem::ToolResult {
        call_id: call.id.clone(),
        text: output.text,
        is_error: output.is_error,
    };
    if session.record_active_round_history(round_id, [HistoryItem::ToolCall(call), result]) {
        Ok(StepOutcome::Continue)
    } else {
        Ok(StepOutcome::Cancelled)
    }
}
