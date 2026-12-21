use super::*;
use std::sync::Arc;

use crate::tools::{EchoTool, Tool};

#[test]
fn model_settings_select_the_wire_name_and_capabilities() {
    let prompt = Prompt {
        instructions: None,
        summary: None,
        max_output_tokens: 128,
        history: Arc::new(vec![HistoryItem::User("hello".into())]),
        step: 1,
        tools: vec![EchoTool.definition()],
    };
    for name in ["deepseek-flash", "deepseek-v4-pro"] {
        let settings = ModelSettings {
            name: name.into(),
            ..ModelSettings::default()
        };
        let adapter = DeepSeekModel::with_settings(None, &settings).unwrap();
        assert_eq!(adapter.context_window_tokens(), Some(1_000_000));
        assert!(adapter.supports_tool_calls());
        let body = request_body(adapter.model, &prompt);
        assert_eq!(body["model"], name);
        assert_eq!(
            adapter.estimate_input_tokens(&prompt).unwrap(),
            estimate_encoded_input(&body, 1).unwrap()
        );
    }
}

#[test]
fn invalid_or_unknown_model_settings_fail_before_a_request() {
    let mut settings = ModelSettings::default();
    for name in ["retired-model", "deepseek-flash ", "DEEPSEEK-FLASH"] {
        settings.name = name.into();
        assert!(matches!(
            DeepSeekModel::with_settings(None, &settings),
            Err(HarnessError::UnsupportedModel { provider: "deepseek", name: actual }) if actual == name
        ));
    }
    settings.name = "  ".into();
    assert!(matches!(
        DeepSeekModel::with_settings(None, &settings),
        Err(HarnessError::InvalidSessionSettings(_))
    ));
    settings.name = "deepseek-flash".into();
    settings.request_timeout = std::time::Duration::ZERO;
    assert!(matches!(
        DeepSeekModel::with_settings(None, &settings),
        Err(HarnessError::InvalidSessionSettings(_))
    ));
}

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

    let body = request_body(DeepSeekModelId::Flash, &prompt);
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
        request_body(DeepSeekModelId::Flash, &text_only)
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
    let body = request_body(DeepSeekModelId::Flash, &prompt);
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

#[cfg(unix)]
#[test]
fn encodes_discovery_as_a_function_and_sends_the_new_tool_array_on_the_next_request() {
    use crate::{
        SessionSettings,
        tools::{ToolMode, ToolSetup},
    };
    use std::collections::BTreeSet;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = SessionSettings::new(temp.path().to_path_buf());
    settings.tools.mode = ToolMode::OnDemand;
    settings.tools.allowed_tools = Some(vec!["apply_patch".to_owned()]);
    let tools = ToolSetup::builtins(&settings).unwrap();
    let mut prompt = Prompt {
        history: Arc::new(vec![HistoryItem::User("Edit one file".to_owned())]),
        instructions: None,
        summary: None,
        max_output_tokens: 512,
        step: 1,
        tools: tools.build_router(true, &BTreeSet::new()).definitions(),
    };
    let first = request_body(DeepSeekModelId::Flash, &prompt);
    assert_eq!(first["tools"].as_array().unwrap().len(), 1);
    assert_eq!(first["tools"][0]["type"], "function");
    assert_eq!(first["tools"][0]["function"]["name"], "tool_search");

    prompt.step = 2;
    let content = r#"{"tools":[{"name":"apply_patch","description":"Edit a file"}]}"#;
    Arc::make_mut(&mut prompt.history).extend([
        HistoryItem::ToolCallBatch(
            ToolCall {
                id: "lookup-1".to_owned(),
                name: "tool_search".to_owned(),
                arguments: r#"{"query":"edit a file"}"#.to_owned(),
                assistant_text: None,
            }
            .into(),
        ),
        HistoryItem::ToolResult {
            call_id: "lookup-1".to_owned(),
            text: content.to_owned(),
            is_error: false,
        },
    ]);
    prompt.tools = tools
        .build_router(true, &BTreeSet::from(["apply_patch".to_owned()]))
        .definitions();
    let second = request_body(DeepSeekModelId::Flash, &prompt);
    assert_eq!(second["tools"][0]["function"]["name"], "apply_patch");
    assert_eq!(
        second["tools"][0]["function"]["parameters"]["required"],
        json!(["path", "old_text", "new_text"])
    );
    assert_eq!(second["tools"][1]["function"]["name"], "tool_search");
    assert_eq!(second["messages"][1]["tool_calls"][0]["id"], "lookup-1");
    assert_eq!(
        second["messages"][2],
        json!({"role": "tool", "tool_call_id": "lookup-1", "content": content})
    );
}

#[test]
fn encodes_interruption_as_system_context_after_tool_results() {
    use super::super::RoundInterruption;

    for (reason, notice) in [
        (RoundInterruption::Cancelled, "round was cancelled"),
        (RoundInterruption::Incomplete, "without a saved outcome"),
    ] {
        let prompt = Prompt {
            instructions: Some("Session instructions".to_owned()),
            summary: None,
            max_output_tokens: 512,
            step: 1,
            tools: Vec::new(),
            history: Arc::new(vec![
                HistoryItem::User("First question".to_owned()),
                HistoryItem::ToolCall(ToolCall {
                    id: "call-1".to_owned(),
                    name: "echo".to_owned(),
                    arguments: "{}".to_owned(),
                    assistant_text: None,
                }),
                HistoryItem::ToolResult {
                    call_id: "call-1".to_owned(),
                    text: "result".to_owned(),
                    is_error: false,
                },
                HistoryItem::RoundInterrupted(reason),
                HistoryItem::User("Follow-up".to_owned()),
            ]),
        };
        let body = request_body(DeepSeekModelId::Flash, &prompt);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["content"], "Session instructions");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call-1");
        assert_eq!(messages[3]["tool_call_id"], "call-1");
        assert_eq!(messages[4]["role"], "system");
        assert!(messages[4]["content"].as_str().unwrap().contains(notice));
        assert_eq!(messages[5]["role"], "user");
    }
}
