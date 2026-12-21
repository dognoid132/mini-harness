mod deepseek;
mod request;

pub use crate::context_manager::{HistoryItem, RoundInterruption, ToolBatch, ToolCall};
pub use deepseek::DeepSeekModel;
pub(crate) use request::request_model;

use crate::{Result, tools::JsonSchema};
use std::{future::Future, sync::Arc};

#[derive(Clone)]
pub struct Prompt {
    pub history: Arc<Vec<HistoryItem>>,
    pub instructions: Option<String>,
    pub summary: Option<String>,
    pub max_output_tokens: usize,
    pub step: usize,
    pub tools: Vec<ToolDefinition>,
}

#[derive(Clone, serde::Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: JsonSchema,
}

pub enum ModelResponse {
    FinalText(String),
    ToolCalls(ToolBatch),
}

pub trait Model: Send + Sync {
    fn supports_tool_calls(&self) -> bool {
        true
    }

    fn context_window_tokens(&self) -> Option<usize> {
        None
    }

    fn estimate_input_tokens(&self, prompt: &Prompt) -> Result<usize> {
        let input = serde_json::json!({
            "instructions": prompt.instructions,
            "summary": prompt.summary,
            "history": prompt.history.as_slice(),
            "tools": prompt.tools,
        });
        estimate_encoded_input(&input, prompt.history.len().saturating_add(2))
    }

    fn generate(&self, prompt: Prompt) -> impl Future<Output = Result<ModelResponse>> + Send;
}

// A local conservative estimate: UTF-8 bytes of the encoded input plus framing.
fn estimate_encoded_input(input: &serde_json::Value, messages: usize) -> Result<usize> {
    Ok(serde_json::to_vec(input)?
        .len()
        .saturating_add(messages.saturating_mul(8)))
}

#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod scripted;
#[cfg(test)]
pub(crate) use scripted::ScriptedModel;
