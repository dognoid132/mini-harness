use super::{HistoryItem, Model, ModelResponse, Prompt};
use crate::{HarnessError, Result};
use std::{collections::VecDeque, sync::Mutex};

#[derive(Default)]
pub(crate) struct ScriptedModel {
    script: Option<Mutex<VecDeque<ModelResponse>>>,
}

impl ScriptedModel {
    pub(crate) fn with_responses(responses: impl IntoIterator<Item = ModelResponse>) -> Self {
        Self {
            script: Some(Mutex::new(responses.into_iter().collect())),
        }
    }
}

impl Model for ScriptedModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        if let Some(script) = &self.script {
            return script
                .lock()
                .expect("model script mutex poisoned")
                .pop_front()
                .ok_or(HarnessError::ModelScriptExhausted { step: prompt.step });
        }

        let input = prompt
            .history
            .iter()
            .rev()
            .find_map(|item| match item {
                HistoryItem::User(input) => Some(input),
                _ => None,
            })
            .expect("round input is recorded before sampling");
        Ok(ModelResponse::FinalText(format!("mock reply: {input}")))
    }
}
