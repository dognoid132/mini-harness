use std::time::Duration;

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{HistoryItem, Model, ModelResponse, Prompt, ToolCall};
use crate::{HarnessError, Result};

const ENDPOINT: &str = "https://api.deepseek.com/chat/completions";
const MODEL_NAME: &str = "deepseek-flash";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

pub struct DeepSeekModel {
    client: Client,
    api_key: Option<String>,
    endpoint: String,
}

impl DeepSeekModel {
    pub fn new(api_key: Option<String>) -> Result<Self> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(HarnessError::ModelTransport)?;
        Ok(Self {
            client,
            api_key: api_key.filter(|key| !key.trim().is_empty()),
            endpoint: ENDPOINT.to_owned(),
        })
    }
}

impl Model for DeepSeekModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        let api_key = self
            .api_key
            .as_deref()
            .ok_or(HarnessError::MissingDeepSeekApiKey)?;
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(api_key)
            .json(&request_body(&prompt))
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

fn request_body(prompt: &Prompt) -> Value {
    let messages: Vec<_> = prompt.history.iter().map(encode_message).collect();
    let mut body = json!({
        "model": MODEL_NAME,
        "messages": messages,
        "stream": false,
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
        HistoryItem::ToolCall(call) => json!({
            "role": "assistant",
            "content": call.assistant_text,
            "tool_calls": [{
                "id": call.id,
                "type": "function",
                "function": { "name": call.name, "arguments": call.arguments },
            }],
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
        "stop" => message
            .content
            .filter(|text| !text.trim().is_empty())
            .map(ModelResponse::FinalText)
            .ok_or(HarnessError::InvalidModelResponse("empty assistant reply")),
        "tool_calls" => {
            let mut calls = message.tool_calls.unwrap_or_default().into_iter();
            let call = calls
                .next()
                .ok_or(HarnessError::InvalidModelResponse("missing tool call"))?;
            if calls.next().is_some() {
                return Err(HarnessError::InvalidModelResponse(
                    "only one tool call is supported per step",
                ));
            }
            if call.kind != "function" || call.id.is_empty() || call.function.name.is_empty() {
                return Err(HarnessError::InvalidModelResponse("invalid function call"));
            }
            Ok(ModelResponse::ToolCall(ToolCall {
                id: call.id,
                name: call.function.name,
                arguments: call.function.arguments,
                assistant_text: message.content,
            }))
        }
        _ => Err(HarnessError::ModelFinish {
            reason: choice.finish_reason,
        }),
    }
}

#[cfg(test)]
mod tests;
