mod deepseek;

pub use crate::context_manager::{HistoryItem, ToolCall};
pub use deepseek::DeepSeekModel;

use crate::Result;
use std::{future::Future, sync::Arc};

pub struct Prompt {
    pub history: Arc<Vec<HistoryItem>>,
    pub step: usize,
    pub tools: Vec<ToolDefinition>,
}

#[derive(Clone)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

pub enum ModelResponse {
    FinalText(String),
    ToolCall(ToolCall),
}

pub trait Model: Send + Sync {
    fn generate(&self, prompt: Prompt) -> impl Future<Output = Result<ModelResponse>> + Send;
}

#[cfg(test)]
mod scripted;
#[cfg(test)]
pub(crate) use scripted::ScriptedModel;
