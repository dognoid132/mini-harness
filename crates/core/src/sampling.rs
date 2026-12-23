use std::collections::{BTreeSet, HashSet};

use crate::{
    Event, HarnessError, Result, ToolCallOutcome,
    model::{Model, ModelResponse, ToolBatch, request_model},
    round::RoundContext,
    task::TaskContext,
    tools::ToolSetup,
};

pub(crate) enum StepOutcome {
    Finished(String),
    Continue { discovered: Vec<String> },
    Cancelled,
}

pub(crate) async fn run_step(
    context: &TaskContext,
    round: &RoundContext,
    number: usize,
    model: &impl Model,
    tools: &ToolSetup,
    discovered: &BTreeSet<String>,
) -> Result<StepOutcome> {
    let session = &context.session;
    let router = tools.build_router(model.supports_tool_calls(), discovered);
    let settings = session.settings();
    let limits = &settings.context;
    let prompt = session.context_snapshot().chat_prompt(
        round.instructions.clone(),
        number,
        router.definitions(),
        limits,
    );
    let limit = limits.input_limit(prompt.max_output_tokens, model.context_window_tokens());
    let estimated = model.estimate_input_tokens(&prompt)?;
    if estimated > limit {
        return Err(HarnessError::ContextBudgetExceeded {
            estimated,
            limit,
            before_first_sample: number == 1,
        });
    }

    let Some(response) = request_model(
        model,
        prompt,
        settings.model.request_timeout,
        &context.cancellation,
    )
    .await?
    else {
        return Ok(StepOutcome::Cancelled);
    };
    let batch = match response {
        ModelResponse::FinalText(reply) => return Ok(StepOutcome::Finished(reply)),
        ModelResponse::ToolCalls(batch) => batch,
    };

    let execution = &settings.execution;
    validate_batch(&batch, execution.max_calls_per_step)?;
    if !session.is_round_running(&round.id) {
        return Ok(StepOutcome::Cancelled);
    }
    session
        .record_tool_batch(&round.id, number, batch.clone())
        .await?;

    let mut discoveries = Vec::new();
    for call in batch.calls {
        if !session.is_round_running(&round.id) {
            return Ok(StepOutcome::Cancelled);
        }
        let Some(handler) = router.handler(&call.name) else {
            session
                .record_tool_result(
                    &round.id,
                    number,
                    call.id,
                    ToolCallOutcome::Rejected,
                    format!("unknown tool: {}", call.name),
                )
                .await?;
            continue;
        };

        if serde_json::from_str::<serde_json::Value>(&call.arguments).is_err() {
            session
                .record_tool_result(
                    &round.id,
                    number,
                    call.id,
                    ToolCallOutcome::Rejected,
                    "tool arguments must be valid JSON".to_owned(),
                )
                .await?;
            continue;
        }

        session
            .record_tool_start(&round.id, number, call.id.clone())
            .await?;
        // The active-round lock orders this dispatch decision against accepted cancellation.
        if !session.is_round_running(&round.id) {
            session
                .record_tool_result(
                    &round.id,
                    number,
                    call.id,
                    ToolCallOutcome::NotStarted,
                    "tool was not dispatched before cancellation".to_owned(),
                )
                .await?;
            return Ok(StepOutcome::Cancelled);
        }
        let tool = context.tool_scope.start(context.cancellation.clone());
        session
            .emit(Event::ToolStarted {
                id: round.id.clone(),
                step: number,
                call_id: call.id.clone(),
                name: call.name.clone(),
            })
            .await;

        let timeout = handler.timeout().unwrap_or(execution.tool_timeout);
        let result = tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => None,
            result = tokio::time::timeout(timeout, handler.execute(&call, &tool)) => Some(result),
        };
        context
            .tool_scope
            .clean_up(execution.cleanup_timeout)
            .await?;
        let Some(result) = result else {
            return Ok(StepOutcome::Cancelled);
        };
        let (status, text, discovered) = match result {
            Ok(result) if result.output.is_error => {
                (ToolCallOutcome::Failed, result.output.text, Vec::new())
            }
            Ok(result) => (
                ToolCallOutcome::Succeeded,
                result.output.text,
                result.discovered,
            ),
            Err(_) => (
                ToolCallOutcome::TimedOut,
                "tool execution timed out".to_owned(),
                Vec::new(),
            ),
        };
        session
            .record_tool_result(&round.id, number, call.id, status, text)
            .await?;
        discoveries.extend(discovered);
    }
    if !session.is_round_running(&round.id) {
        return Ok(StepOutcome::Cancelled);
    }
    Ok(StepOutcome::Continue {
        discovered: discoveries,
    })
}

fn validate_batch(batch: &ToolBatch, limit: usize) -> Result<()> {
    if batch.calls.len() > limit {
        return Err(HarnessError::TooManyToolCalls {
            count: batch.calls.len(),
            limit,
        });
    }
    let mut ids = HashSet::with_capacity(batch.calls.len());
    if batch.calls.is_empty()
        || batch.calls.iter().any(|call| {
            call.id.trim().is_empty()
                || call.name.trim().is_empty()
                || !ids.insert(call.id.as_str())
        })
    {
        return Err(HarnessError::InvalidModelResponse(
            "tool batch has missing or duplicate call identifiers",
        ));
    }
    Ok(())
}
