use std::sync::Arc;

use crate::{
    Result,
    context_manager::HistoryItem,
    model::{Model, ModelResponse, Prompt, ToolDefinition},
};

pub(crate) struct StepContext {
    pub(crate) number: usize,
    pub(crate) history: Arc<Vec<HistoryItem>>,
    pub(crate) tools: Vec<ToolDefinition>,
}

pub(crate) async fn sample_step(model: &impl Model, context: StepContext) -> Result<ModelResponse> {
    model
        .generate(Prompt {
            history: context.history,
            step: context.number,
            tools: context.tools,
        })
        .await
}
