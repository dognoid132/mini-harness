use std::{collections::BTreeSet, sync::Arc};

use super::{SessionTask, TaskContext, TaskOutput};
use crate::{
    HarnessError, Result,
    model::{Model, ModelResponse, request_model},
    tools::ToolSetup,
};

pub(crate) struct CompactTask<M> {
    pub(crate) model: Arc<M>,
    pub(crate) tools: Arc<ToolSetup>,
}

impl<M: Model + 'static> SessionTask for CompactTask<M> {
    async fn run(self, context: TaskContext) -> Result<Option<TaskOutput>> {
        let snapshot = context.session.context_snapshot();
        let settings = context.session.settings();
        let Some(plan) = snapshot.plan_compact(self.model.as_ref(), &settings.context)? else {
            return Ok(Some(TaskOutput {
                reply: "No older dialogue to compact.".to_owned(),
                history: Vec::new(),
                summary: None,
            }));
        };
        let (prompt, through_round, has_more) = plan.into_request();
        let Some(response) = request_model(
            self.model.as_ref(),
            prompt,
            settings.model.request_timeout,
            &context.cancellation,
        )
        .await?
        else {
            return Ok(None);
        };
        let ModelResponse::FinalText(text) = response else {
            return Err(HarnessError::InvalidSummary(
                "summarization returned a tool call",
            ));
        };

        let (candidate, over_budget) = snapshot.validate_summary(
            self.model.as_ref(),
            &settings.context,
            through_round,
            text,
            settings.instructions.clone(),
            self.tools
                .build_router(self.model.supports_tool_calls(), &BTreeSet::new())
                .definitions(),
        )?;
        let reply = match (over_budget, has_more) {
            (true, true) => {
                "Compacted earlier dialogue. The prompt is still over budget. Try /compact again."
            }
            (true, false) => {
                "Compacted earlier dialogue. The prompt is still over budget. Try a shorter input or a new session."
            }
            (false, _) => "Compacted earlier dialogue.",
        };
        Ok(Some(TaskOutput {
            reply: reply.to_owned(),
            history: Vec::new(),
            summary: Some(candidate),
        }))
    }
}
