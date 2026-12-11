use super::*;
use std::sync::Arc;

use crate::tools::{EchoTool, Tool};

#[test]
fn encodes_conversation_and_tool_pair_for_follow_up() {
    let call = ToolCall {
        id: "call-1".to_owned(),
        name: "echo".to_owned(),
        arguments: r#"{"text":"example"}"#.to_owned(),
        assistant_text: Some("I will echo the text.".to_owned()),
    };
    let prompt = Prompt {
        instructions: Some("Use repository evidence.".to_owned()),
        summary: Some("Earlier decisions.".to_owned()),
        max_output_tokens: 512,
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
        tools: vec![EchoTool.definition()],
    };

    let body = request_body("deepseek-flash", &prompt);
    assert_eq!(body["model"], "deepseek-flash");
    assert_eq!(body["thinking"]["type"], "disabled");
    assert_eq!(body["stream"], false);
    assert_eq!(body["max_tokens"], 512);
    assert_eq!(
        body["tools"][0],
        json!({
            "type": "function",
            "function": {
                "name": "echo",
                "description": "Return the provided text unchanged.",
                "parameters": {
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"],
                },
            },
        })
    );
    let mut text_only = prompt.clone();
    text_only.tools.clear();
    assert!(
        request_body("deepseek-flash", &text_only)
            .get("tools")
            .is_none()
    );
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "Use repository evidence."},
            {"role": "assistant", "content": "Summary of earlier conversation:\nEarlier decisions."},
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
    let ModelResponse::ToolCalls(parsed) = decode(
        "tool_calls",
        json!({
            "content": "I will echo the text.",
            "tool_calls": [call.clone()],
        }),
    )
    .unwrap() else {
        panic!("expected a tool call")
    };
    assert_eq!(parsed.calls[0].id, "call-1");
    assert_eq!(parsed.calls[0].name, "echo");
    assert_eq!(
        parsed.assistant_text.as_deref(),
        Some("I will echo the text.")
    );
    let mut second = call.clone();
    second["id"] = json!("call-2");
    assert!(matches!(
        decode("tool_calls", json!({"tool_calls": [call, second]})),
        Ok(ModelResponse::ToolCalls(batch)) if batch.calls.len() == 2 && batch.calls[1].id == "call-2"
    ));
}

#[tokio::test]
async fn missing_key_fails_before_sending_request() {
    let model = DeepSeekModel::new(None).unwrap();
    let prompt = Prompt {
        history: Arc::new(Vec::new()),
        instructions: None,
        summary: None,
        max_output_tokens: 512,
        tools: Vec::new(),
        step: 1,
    };
    assert!(matches!(
        model.generate(prompt).await,
        Err(HarnessError::MissingDeepSeekApiKey)
    ));
}

#[test]
fn encodes_one_assistant_message_for_the_whole_tool_batch() {
    let calls = ["first", "second"].map(|id| ToolCall {
        id: id.to_owned(),
        name: "echo".to_owned(),
        arguments: "{}".to_owned(),
        assistant_text: None,
    });
    let mut history = vec![HistoryItem::ToolCallBatch(ToolBatch {
        assistant_text: Some("Checking two files.".to_owned()),
        calls: calls.to_vec(),
    })];
    history.extend(calls.into_iter().map(|call| HistoryItem::ToolResult {
        call_id: call.id,
        text: "result".to_owned(),
        is_error: false,
    }));
    let prompt = Prompt {
        history: Arc::new(history),
        instructions: None,
        summary: None,
        max_output_tokens: 512,
        step: 2,
        tools: Vec::new(),
    };
    let body = request_body("deepseek-flash", &prompt);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "Checking two files.");
    for (index, id) in ["first", "second"].into_iter().enumerate() {
        assert_eq!(messages[0]["tool_calls"][index]["id"], id);
        assert_eq!(messages[index + 1]["role"], "tool");
        assert_eq!(messages[index + 1]["tool_call_id"], id);
    }
}
