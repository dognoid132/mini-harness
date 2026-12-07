use super::*;
use std::sync::Arc;

use crate::model::ToolDefinition;

#[test]
fn encodes_conversation_and_tool_pair_for_follow_up() {
    let call = ToolCall {
        id: "call-1".to_owned(),
        name: "echo".to_owned(),
        arguments: r#"{"text":"example"}"#.to_owned(),
        assistant_text: Some("I will echo the text.".to_owned()),
    };
    let prompt = Prompt {
        history: Arc::new(vec![
            HistoryItem::User("first".to_owned()),
            HistoryItem::Assistant("previous reply".to_owned()),
            HistoryItem::User("second".to_owned()),
            HistoryItem::ToolCall(call),
            HistoryItem::ToolResult {
                call_id: "call-1".to_owned(),
                text: "example".to_owned(),
                is_error: false,
            },
        ]),
        step: 2,
        tools: vec![ToolDefinition {
            name: "echo".to_owned(),
            description: "Return text".to_owned(),
            parameters: json!({"type": "object"}),
        }],
    };

    let body = request_body(&prompt);
    assert_eq!(body["model"], "deepseek-flash");
    assert_eq!(body["thinking"]["type"], "disabled");
    assert_eq!(body["stream"], false);
    assert_eq!(body["tools"][0]["function"]["name"], "echo");
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "previous reply"},
            {"role": "user", "content": "second"},
            {"role": "assistant", "content": "I will echo the text.", "tool_calls": [{
                "type": "function", "id": "call-1",
                "function": {"name": "echo", "arguments": r#"{"text":"example"}"#}
            }]},
            {"role": "tool", "tool_call_id": "call-1", "content": "example"},
        ])
    );
}

#[test]
fn decodes_text_tools_and_incomplete_responses() {
    fn decode(reason: &str, message: Value) -> Result<ModelResponse> {
        let data = json!({"choices": [{"finish_reason": reason, "message": message}]});
        decode_completion(serde_json::from_value(data).unwrap())
    }
    assert!(matches!(
        decode("stop", json!({"content": "answer"})),
        Ok(ModelResponse::FinalText(text)) if text == "answer"
    ));
    assert!(matches!(
        decode("length", json!({"content": "partial"})),
        Err(HarnessError::ModelFinish { reason }) if reason == "length"
    ));

    let call = json!({
        "id": "call-1",
        "type": "function",
        "function": {"name": "echo", "arguments": r#"{"text":"example"}"#},
    });
    let ModelResponse::ToolCall(parsed) = decode(
        "tool_calls",
        json!({
            "content": "I will echo the text.",
            "tool_calls": [call.clone()],
        }),
    )
    .unwrap() else {
        panic!("expected a tool call")
    };
    assert_eq!(parsed.id, "call-1");
    assert_eq!(parsed.name, "echo");
    assert_eq!(
        parsed.assistant_text.as_deref(),
        Some("I will echo the text.")
    );
    assert!(matches!(
        decode("tool_calls", json!({"tool_calls": [call.clone(), call]})),
        Err(HarnessError::InvalidModelResponse(_))
    ));
}

#[tokio::test]
async fn missing_key_fails_before_sending_request() {
    let model = DeepSeekModel::new(None).unwrap();
    let prompt = Prompt {
        history: Arc::new(Vec::new()),
        tools: Vec::new(),
        step: 1,
    };
    assert!(matches!(
        model.generate(prompt).await,
        Err(HarnessError::MissingDeepSeekApiKey)
    ));
}
