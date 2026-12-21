use std::{sync::Arc, time::Duration};

use tokio::sync::mpsc;

use crate::{
    Event, Result, RoundId, RoundOutcome, SessionHandle, SessionSettings, SessionStore,
    ToolCallOutcome,
    model::{
        HistoryItem, Model, ModelResponse, Prompt, ScriptedModel, ToolBatch, ToolCall,
        ToolDefinition,
    },
    tools::{
        JsonSchema, Tool, ToolExecutionContext, ToolFuture, ToolOutput, ToolRegistry, ToolSetup,
    },
};

struct CountLinesTool(mpsc::UnboundedSender<ToolCall>);

impl Tool for CountLinesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "count_lines".into(),
            description: "Count lines in the supplied text.".into(),
            parameters: JsonSchema::object([("text", JsonSchema::String)], &["text"]),
        }
    }

    fn execute<'a>(&'a self, call: &'a ToolCall, _: &'a ToolExecutionContext) -> ToolFuture<'a> {
        #[derive(serde::Deserialize)]
        struct Args {
            text: String,
        }

        Box::pin(async move {
            self.0.send(call.clone()).unwrap();
            let args: Args = serde_json::from_str(&call.arguments).unwrap();
            ToolOutput {
                text: args.text.lines().count().to_string(),
                is_error: false,
            }
        })
    }
}

struct ObservedModel {
    script: ScriptedModel,
    prompts: mpsc::UnboundedSender<Prompt>,
    supports_tools: bool,
}

impl Model for ObservedModel {
    fn supports_tool_calls(&self) -> bool {
        self.supports_tools
    }

    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        self.prompts.send(prompt.clone()).unwrap();
        self.script.generate(prompt).await
    }
}

fn call(id: &str, text: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "count_lines".into(),
        arguments: serde_json::json!({ "text": text }).to_string(),
        assistant_text: None,
    }
}

#[derive(Clone, Copy)]
enum Access {
    Allowed,
    ExcludedByAllowlist,
    DisabledBySession,
    UnsupportedByModel,
}

async fn run_round(
    handle: SessionHandle,
    input: &str,
    reply: &str,
) -> (RoundId, std::vec::IntoIter<Event>) {
    let round = handle.submit_round(input.into()).await.unwrap().unwrap();
    let mut events = Vec::new();
    handle
        .join_with_events(|event| events.push(event))
        .await
        .unwrap();
    let mut events = events.into_iter();
    assert!(matches!(events.next(), Some(Event::Queued(id)) if id == round));
    assert!(matches!(events.next(), Some(Event::Started(id)) if id == round));
    assert!(matches!(
        events.next_back(),
        Some(Event::Finished { id, outcome: RoundOutcome::Completed(output) })
            if id == round && output == reply
    ));
    (round, events)
}

async fn run_extension(store: SessionStore, mut settings: SessionSettings, access: Access) {
    match access {
        Access::ExcludedByAllowlist => settings.tools.allowed_tools = Some(vec![]),
        Access::DisabledBySession => settings.tools.supports_tool_calls = false,
        _ => {}
    }
    let allowed = matches!(access, Access::Allowed);
    // Reverse lexical order so sorting by ID cannot masquerade as dispatch order.
    let batch = ToolBatch {
        assistant_text: None,
        calls: vec![call("lines-z", "first\n\n第三行\n"), call("lines-a", "one")],
    };
    let (prompts, mut sampled) = mpsc::unbounded_channel();
    let model = Arc::new(ObservedModel {
        prompts,
        supports_tools: !matches!(access, Access::UnsupportedByModel),
        // Even when no tools are declared, force the model to request one.
        script: ScriptedModel::with_responses([
            ModelResponse::ToolCalls(batch.clone()),
            ModelResponse::FinalText("done".into()),
            ModelResponse::FinalText("recalled".into()),
        ]),
    });
    let (calls, mut executed) = mpsc::unbounded_channel();
    let handle = SessionHandle::new_with_tools(store.clone(), settings, |config| {
        let mut registry = ToolRegistry::default();
        registry.register(CountLinesTool(calls))?;
        let setup = ToolSetup::new(registry, config.tools.clone());
        Ok((model.clone(), Arc::new(setup)))
    })
    .await
    .unwrap();
    let session_id = handle.session_id();
    let (round, mut events) = run_round(handle, "count both", "done").await;

    let first = sampled.try_recv().unwrap();
    assert_eq!(first.step, 1);
    let mut history = vec![HistoryItem::User("count both".into())];
    assert_eq!(*first.history, history);
    if allowed {
        assert_eq!(
            serde_json::to_value(&first.tools).unwrap(),
            serde_json::json!([{
                "name": "count_lines",
                "description": "Count lines in the supplied text.",
                "parameters": {
                    "type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]
                }
            }])
        );
    } else {
        assert!(first.tools.is_empty());
    }

    history.push(HistoryItem::ToolCallBatch(batch.clone()));
    for (call, answer) in batch.calls.iter().zip(["3", "1"]) {
        if allowed {
            assert_eq!(&executed.try_recv().unwrap(), call);
            assert!(matches!(
                events.next(),
                Some(Event::ToolStarted { id, step: 1, call_id, name })
                    if id == round && call_id == call.id && name == call.name
            ));
        }
        let Some(Event::ToolFinished {
            id,
            step,
            call_id,
            outcome,
            text,
        }) = events.next()
        else {
            panic!("expected ToolFinished for {}", call.id);
        };
        assert_eq!(id, round);
        assert_eq!(step, 1);
        assert_eq!(call_id, call.id);
        if allowed {
            assert_eq!(outcome, ToolCallOutcome::Succeeded);
            assert_eq!(text, answer);
        } else {
            assert_eq!(outcome, ToolCallOutcome::Rejected);
            assert!(!text.trim().is_empty());
        }
        history.push(HistoryItem::ToolResult {
            call_id,
            text,
            is_error: !allowed,
        });
    }
    assert!(executed.try_recv().is_err());
    assert!(events.next().is_none());

    let second = sampled.try_recv().unwrap();
    assert_eq!(second.step, 2);
    assert_eq!(*second.history, history);
    assert_eq!(
        serde_json::to_value(&second.tools).unwrap(),
        serde_json::to_value(&first.tools).unwrap()
    );
    assert!(sampled.try_recv().is_err());

    // Reopen through the ordinary built-in registry. Historical results must
    // survive even when the test-only handler is no longer installed.
    let mut resumed = SessionHandle::get(store, session_id, |_| Ok(model))
        .await
        .unwrap();
    let transcript = resumed.take_resume_transcript();
    assert_eq!(transcript.len(), 1);
    assert_eq!(transcript[0].id, round);
    assert_eq!(transcript[0].prompt, "count both");
    assert_eq!(transcript[0].reply, "done");
    let (follow_up, mut tail) = run_round(resumed, "recall", "recalled").await;
    assert_ne!(follow_up, round);
    assert!(tail.next().is_none(), "recovery must not replay tool calls");
    history.extend([
        HistoryItem::Assistant("done".into()),
        HistoryItem::User("recall".into()),
    ]);
    let restored = sampled.try_recv().unwrap();
    assert_eq!(restored.step, 1);
    assert_eq!(*restored.history, history);
    assert!(!restored.tools.iter().any(|tool| tool.name == "count_lines"));
    assert!(sampled.try_recv().is_err());
}

async fn check_both_stores(access: Access) {
    let dir = tempfile::tempdir().unwrap();
    let settings = SessionSettings::new(dir.path().to_owned());
    for store in [
        SessionStore::in_memory(),
        SessionStore::new(dir.path().to_owned()),
    ] {
        tokio::time::timeout(
            Duration::from_secs(5),
            run_extension(store, settings.clone(), access),
        )
        .await
        .expect("tool round or recovery stalled");
    }
}

#[tokio::test]
async fn registered_tool_runs_in_order_and_results_survive_reopen() {
    check_both_stores(Access::Allowed).await;
}

#[tokio::test]
async fn allowlist_excludes_registered_tool_from_declaration_and_execution() {
    check_both_stores(Access::ExcludedByAllowlist).await;
}

#[tokio::test]
async fn session_can_disable_registered_tool_despite_model_support() {
    check_both_stores(Access::DisabledBySession).await;
}

#[tokio::test]
async fn model_without_tool_support_cannot_trigger_registered_tool() {
    check_both_stores(Access::UnsupportedByModel).await;
}
