mod config;

use std::sync::atomic::{AtomicUsize, Ordering};

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    HistoryItem, Model, ModelResponse, Prompt, ToolBatch, ToolCall, estimate_encoded_input,
};
use crate::{HarnessError, ModelSettings, Result};
use config::DeepSeekModelId;

const ENDPOINT: &str = "https://api.deepseek.com/chat/completions";

pub struct DeepSeekModel {
    client: Client,
    api_key: Option<String>,
    endpoint: String,
    model: DeepSeekModelId,
    estimate_adjustment: AtomicUsize,
}

impl DeepSeekModel {
    pub fn new(api_key: Option<String>) -> Result<Self> {
        Self::with_settings(api_key, &ModelSettings::default())
    }

    pub fn with_settings(api_key: Option<String>, settings: &ModelSettings) -> Result<Self> {
        settings.validate()?;
        let model = DeepSeekModelId::parse(&settings.name)?;
        let client = Client::builder()
            .timeout(settings.request_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(HarnessError::ModelTransport)?;
        Ok(Self {
            client,
            api_key: api_key.filter(|key| !key.trim().is_empty()),
            endpoint: ENDPOINT.to_owned(),
            model,
            estimate_adjustment: AtomicUsize::new(0),
        })
    }
}

impl Model for DeepSeekModel {
    fn supports_tool_calls(&self) -> bool {
        self.model.supports_tool_calls()
    }

    fn context_window_tokens(&self) -> Option<usize> {
        Some(self.model.context_window_tokens())
    }

    fn estimate_input_tokens(&self, prompt: &Prompt) -> Result<usize> {
        let body = request_body(self.model, prompt);
        Ok(
            estimate_encoded_input(&body, body["messages"].as_array().map_or(0, Vec::len))?
                .saturating_add(self.estimate_adjustment.load(Ordering::Relaxed)),
        )
    }

    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        let api_key = self
            .api_key
            .as_deref()
            .ok_or(HarnessError::MissingDeepSeekApiKey)?;
        let body = request_body(self.model, &prompt);
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(api_key)
            .json(&body)
            .send()
            .await
            .map_err(map_request_error)?;
        let status = response.status();
        if !status.is_success() {
            return Err(HarnessError::ModelHttp {
                status: status.as_u16(),
            });
        }
        let completion: Completion = response.json().await.map_err(map_request_error)?;
        if let Some(usage) = &completion.usage {
            let estimate =
                estimate_encoded_input(&body, body["messages"].as_array().map_or(0, Vec::len))?;
            self.estimate_adjustment.fetch_max(
                usage.prompt_tokens.saturating_sub(estimate),
                Ordering::Relaxed,
            );
        }
        decode_completion(completion)
    }
}

fn map_request_error(error: reqwest::Error) -> HarnessError {
    if error.is_timeout() {
        HarnessError::ModelTimeout
    } else {
        HarnessError::ModelTransport(error)
    }
}

fn request_body(model: DeepSeekModelId, prompt: &Prompt) -> Value {
    let instructions = prompt
        .instructions
        .as_ref()
        .map(|text| json!({ "role": "system", "content": text }));
    let summary = prompt.summary.as_ref().map(|text| {
        json!({
            "role": "assistant",
            "content": format!("Summary of earlier conversation:\n{text}"),
        })
    });
    let messages: Vec<_> = instructions
        .into_iter()
        .chain(summary)
        .chain(prompt.history.iter().map(encode_message))
        .collect();
    let mut body = json!({
        "model": model.as_str(),
        "messages": messages,
        "stream": false,
        "max_tokens": prompt.max_output_tokens,
        "thinking": { "type": "disabled" },
    });
    if !prompt.tools.is_empty() {
        let tools: Vec<_> = prompt
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    },
                })
            })
            .collect();
        body["tools"] = json!(tools);
    }
    body
}

fn encode_message(item: &HistoryItem) -> Value {
    match item {
        HistoryItem::User(text) => json!({ "role": "user", "content": text }),
        HistoryItem::Assistant(text) => json!({ "role": "assistant", "content": text }),
        HistoryItem::RoundInterrupted(reason) => {
            let notice = match reason {
                super::RoundInterruption::Cancelled => "The preceding round was cancelled.",
                super::RoundInterruption::Incomplete => {
                    "The preceding round stopped without a saved outcome."
                }
            };
            json!({
                "role": "system",
                "content": format!(
                    "<round_interrupted>{notice} Side effects may already exist. Verify their current state before retrying an action.</round_interrupted>"
                ),
            })
        }
        HistoryItem::ToolCall(call) => json!({
            "role": "assistant",
            "content": call.assistant_text,
            "tool_calls": [{
                "id": call.id,
                "type": "function",
                "function": { "name": call.name, "arguments": call.arguments },
            }],
        }),
        HistoryItem::ToolCallBatch(batch) => json!({
            "role": "assistant",
            "content": batch.assistant_text,
            "tool_calls": batch.calls.iter().map(|call| json!({
                "id": call.id,
                "type": "function",
                "function": { "name": call.name, "arguments": call.arguments },
            })).collect::<Vec<_>>(),
        }),
        HistoryItem::ToolResult { call_id, text, .. } => json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": text,
        }),
    }
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: usize,
}

#[derive(Deserialize)]
struct Choice {
    finish_reason: String,
    message: AssistantMessage,
}

#[derive(Deserialize)]
struct AssistantMessage {
    content: Option<String>,
    tool_calls: Option<Vec<WireToolCall>>,
}

#[derive(Deserialize)]
struct WireToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: WireFunction,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    arguments: String,
}

fn decode_completion(completion: Completion) -> Result<ModelResponse> {
    let choice = completion
        .choices
        .into_iter()
        .next()
        .ok_or(HarnessError::InvalidModelResponse("no completion choice"))?;
    let message = choice.message;
    match choice.finish_reason.as_str() {
        "stop"
            if message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty()) =>
        {
            Err(HarnessError::InvalidModelResponse(
                "tool calls without a tool_calls finish reason",
            ))
        }
        "stop" => message
            .content
            .filter(|text| !text.trim().is_empty())
            .map(ModelResponse::FinalText)
            .ok_or(HarnessError::InvalidModelResponse("empty assistant reply")),
        "tool_calls" => {
            let calls = message.tool_calls.unwrap_or_default();
            if calls.is_empty() {
                return Err(HarnessError::InvalidModelResponse("missing tool call"));
            }
            let calls = calls
                .into_iter()
                .map(|call| {
                    if call.kind != "function"
                        || call.id.trim().is_empty()
                        || call.function.name.trim().is_empty()
                    {
                        return Err(HarnessError::InvalidModelResponse("invalid function call"));
                    }
                    Ok(ToolCall {
                        id: call.id,
                        name: call.function.name,
                        arguments: call.function.arguments,
                        assistant_text: None,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(ModelResponse::ToolCalls(ToolBatch {
                assistant_text: message.content,
                calls,
            }))
        }
        _ => Err(HarnessError::ModelFinish {
            reason: choice.finish_reason,
        }),
    }
}

#[cfg(test)]
mod tests;
