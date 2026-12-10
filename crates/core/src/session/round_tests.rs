use super::{Session, SessionState, Submission, handler};
use crate::{
    HarnessError, Result,
    context_manager::{HistoryItem, ToolCall},
    model::{Model, ModelResponse, Prompt, ScriptedModel, ToolDefinition},
    protocol::{ClientOp, Event, Op},
    round::{RoundId, RoundOutcome, TurnInput},
    task::{RegularTask, TaskFinished},
    tools::{EchoTool, Tool, ToolCatalog, ToolFuture, ToolOutput, ToolSettings, ToolSetup},
};
use std::sync::Arc;
use tokio::sync::{Notify, mpsc, oneshot};

struct ObservedModel {
    script: ScriptedModel,
    prompts: mpsc::Sender<Prompt>,
    pause_at: Option<usize>,
    release: Notify,
}

impl ObservedModel {
    fn new(
        responses: impl IntoIterator<Item = ModelResponse>,
        pause_at: Option<usize>,
    ) -> (Arc<Self>, mpsc::Receiver<Prompt>) {
        let (prompts, rx) = mpsc::channel(16);
        let model = Arc::new(Self {
            script: ScriptedModel::with_responses(responses),
            prompts,
            pause_at,
            release: Notify::new(),
        });
        (model, rx)
    }
}

impl Model for ObservedModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        let request = Prompt {
            history: Arc::clone(&prompt.history),
            step: prompt.step,
            tools: prompt.tools.clone(),
        };
        assert!(self.prompts.try_send(request).is_ok());
        if self.pause_at == Some(prompt.step) {
            self.release.notified().await;
        }
        self.script.generate(prompt).await
    }
}

fn new_session() -> Arc<Session> {
    let (events, _rx) = mpsc::channel(1);
    Arc::new(Session::new(SessionState::default(), events))
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: r#"{"text":"payload"}"#.to_owned(),
        assistant_text: None,
    }
}

fn echo_catalog() -> ToolCatalog {
    let mut catalog = ToolCatalog::default();
    catalog.register(EchoTool).unwrap();
    catalog
}

fn all_tools(catalog: ToolCatalog) -> Arc<ToolSetup> {
    Arc::new(ToolSetup::new(
        catalog,
        ToolSettings {
            supports_tool_calls: true,
            allowed_tools: None,
        },
    ))
}

fn start(
    session: &Arc<Session>,
    model: Arc<ObservedModel>,
) -> (RoundId, oneshot::Receiver<RoundOutcome>) {
    start_with_tools(session, model, all_tools(echo_catalog()))
}

fn start_with_tools(
    session: &Arc<Session>,
    model: Arc<ObservedModel>,
    tools: Arc<ToolSetup>,
) -> (RoundId, oneshot::Receiver<RoundOutcome>) {
    let id = RoundId::new();
    let finished = session.spawn_task(
        id.clone(),
        RegularTask {
            input: TurnInput {
                prompt: "question".to_owned(),
            },
            model,
            tools,
        },
    );
    (id, finished)
}

async fn finish(
    session: &Session,
    (id, finished): (RoundId, oneshot::Receiver<RoundOutcome>),
) -> RoundOutcome {
    let outcome = finished.await.unwrap();
    session
        .on_task_finished(TaskFinished { id, outcome })
        .await
        .unwrap()
}

#[tokio::test]
async fn final_text_returns_after_one_sample_and_commits_once() {
    let session = new_session();
    let (model, mut prompts) =
        ObservedModel::new([ModelResponse::FinalText("answer".to_owned())], None);
    let outcome = finish(&session, start(&session, model)).await;
    assert!(matches!(outcome, RoundOutcome::Completed(reply) if reply == "answer"));

    let first = prompts.try_recv().unwrap();
    let user = HistoryItem::User("question".to_owned());
    assert_eq!(first.step, 1);
    assert_eq!(first.history.as_slice(), std::slice::from_ref(&user));
    assert!(prompts.try_recv().is_err());
    assert_eq!(
        session.history_snapshot().as_slice(),
        [user, HistoryItem::Assistant("answer".to_owned())]
    );
}

#[tokio::test]
async fn tool_result_is_included_in_the_second_prompt() {
    for (name, text, is_error) in [
        ("echo", "payload", false),
        ("missing", "unknown tool: missing", true),
    ] {
        let session = new_session();
        let tool_call = call("call-1", name);
        let (model, mut prompts) = ObservedModel::new(
            [
                ModelResponse::ToolCall(tool_call.clone()),
                ModelResponse::FinalText("done".to_owned()),
            ],
            None,
        );
        let outcome = finish(&session, start(&session, model)).await;
        assert!(matches!(outcome, RoundOutcome::Completed(reply) if reply == "done"));

        let first = prompts.try_recv().unwrap();
        assert_eq!(
            first.history.as_slice(),
            [HistoryItem::User("question".to_owned())]
        );
        let second = prompts.try_recv().unwrap();
        assert_eq!(second.step, 2);
        assert_eq!(
            second.history.as_slice(),
            [
                HistoryItem::User("question".to_owned()),
                HistoryItem::ToolCall(tool_call),
                HistoryItem::ToolResult {
                    call_id: "call-1".to_owned(),
                    text: text.to_owned(),
                    is_error
                },
            ],
        );
        assert!(prompts.try_recv().is_err());
    }
}

#[tokio::test]
async fn sampling_budget_allows_final_text_or_records_the_last_tool_result() {
    for final_text in [false, true] {
        let session = new_session();
        let mut responses: Vec<_> = (1..=7)
            .map(|step| ModelResponse::ToolCall(call(&format!("call-{step}"), "echo")))
            .collect();
        responses.push(if final_text {
            ModelResponse::FinalText("last step".to_owned())
        } else {
            ModelResponse::ToolCall(call("call-8", "echo"))
        });
        responses.push(ModelResponse::FinalText("one too many".to_owned()));
        let (model, mut prompts) = ObservedModel::new(responses, None);
        let outcome = finish(&session, start(&session, model)).await;

        for step in 1..=8 {
            assert_eq!(prompts.try_recv().unwrap().step, step);
        }
        assert!(prompts.try_recv().is_err());
        let history = session.history_snapshot();
        if final_text {
            assert!(matches!(outcome, RoundOutcome::Completed(reply) if reply == "last step"));
            assert_eq!(
                history.last(),
                Some(&HistoryItem::Assistant("last step".to_owned()))
            );
        } else {
            assert!(matches!(
                outcome,
                RoundOutcome::Failed(HarnessError::StepBudgetExceeded { limit: 8 })
            ));
            assert_eq!(history.len(), 17);
            assert!(
                matches!(history.last(), Some(HistoryItem::ToolResult { call_id, .. }) if call_id == "call-8")
            );
        }
    }
}

#[tokio::test]
async fn cancellation_keeps_completed_history_and_drops_the_pending_sample() {
    let session = new_session();
    let (model, mut prompts) = ObservedModel::new(
        [
            ModelResponse::ToolCall(call("completed", "echo")),
            ModelResponse::FinalText("must not be committed".to_owned()),
        ],
        Some(2),
    );
    let running = start(&session, model);
    prompts.recv().await.unwrap();
    let second = prompts.recv().await.unwrap();
    assert_eq!(second.step, 2);

    assert!(session.request_cancel(&running.0));
    assert!(matches!(
        finish(&session, running).await,
        RoundOutcome::Cancelled
    ));
    assert_eq!(
        session.history_snapshot().as_slice(),
        [
            HistoryItem::User("question".to_owned()),
            HistoryItem::ToolCall(call("completed", "echo")),
            HistoryItem::ToolResult {
                call_id: "completed".to_owned(),
                text: "payload".to_owned(),
                is_error: false
            },
        ],
    );
}

#[tokio::test]
async fn queued_round_samples_history_after_predecessor_finishes() {
    let (events, _rx_event) = mpsc::channel(16);
    let session = Arc::new(Session::new(SessionState::default(), events));
    let (tx, rx) = mpsc::channel(4);
    let (model, mut prompts) = ObservedModel::new(
        [
            ModelResponse::FinalText("first reply".to_owned()),
            ModelResponse::FinalText("second reply".to_owned()),
        ],
        Some(1),
    );
    let worker = tokio::spawn(handler::submission_loop(
        Arc::clone(&session),
        rx,
        Arc::clone(&model),
        all_tools(echo_catalog()),
    ));

    for input in ["first", "second"] {
        let (reply, receipt) = oneshot::channel();
        let op = ClientOp::RoundInput {
            prompt: input.to_owned(),
        };
        assert!(tx.send(Submission::Client { op, reply }).await.is_ok());
        assert!(receipt.await.unwrap().is_some());
        if input == "first" {
            let first = prompts.recv().await.unwrap();
            assert_eq!(
                first.history.as_slice(),
                [HistoryItem::User("first".to_owned())]
            );
        }
    }
    assert!(prompts.try_recv().is_err());

    drop(tx);
    model.release.notify_one();
    let second = prompts.recv().await.unwrap();
    assert_eq!(
        second.history.as_slice(),
        [
            HistoryItem::User("first".to_owned()),
            HistoryItem::Assistant("first reply".to_owned()),
            HistoryItem::User("second".to_owned()),
        ],
    );
    model.release.notify_one();
    worker.await.unwrap();
}

#[derive(Default)]
struct TestTool {
    pause: Option<Arc<Notify>>,
}

impl Tool for TestTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "test_tool".to_owned(),
            description: "Return a fixed test result.".to_owned(),
            parameters: serde_json::json!({ "type": "object" }),
        }
    }

    fn execute<'a>(&'a self, call: &'a ToolCall) -> ToolFuture<'a> {
        Box::pin(async move {
            assert_eq!(call.name, "test_tool");
            if let Some(started) = &self.pause {
                started.notify_one();
                std::future::pending().await
            } else {
                ToolOutput {
                    text: "test result".to_owned(),
                    is_error: false,
                }
            }
        })
    }
}

#[tokio::test]
async fn two_registered_tools_are_declared_and_dispatched_by_name() {
    let mut catalog = echo_catalog();
    catalog.register(TestTool::default()).unwrap();
    let session = new_session();
    let (model, mut prompts) = ObservedModel::new(
        [
            ModelResponse::ToolCall(call("echo-1", "echo")),
            ModelResponse::ToolCall(call("test-1", "test_tool")),
            ModelResponse::FinalText("done".to_owned()),
        ],
        None,
    );
    let running = start_with_tools(&session, model, all_tools(catalog));
    assert!(matches!(
        finish(&session, running).await,
        RoundOutcome::Completed(reply) if reply == "done"
    ));

    let first = prompts.try_recv().unwrap();
    let names: Vec<_> = first.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["echo", "test_tool"]);
    for (id, text) in [("echo-1", "payload"), ("test-1", "test result")] {
        let next = prompts.try_recv().unwrap();
        assert_eq!(
            next.history.last(),
            Some(&HistoryItem::ToolResult {
                call_id: id.to_owned(),
                text: text.to_owned(),
                is_error: false,
            }),
        );
    }
}

#[tokio::test]
async fn model_capability_and_allowlist_control_declaration_and_execution() {
    for (supports_tool_calls, visible) in [(true, &["test_tool"][..]), (false, &[][..])] {
        let mut catalog = echo_catalog();
        catalog.register(TestTool::default()).unwrap();
        let tools = Arc::new(ToolSetup::new(
            catalog,
            ToolSettings {
                supports_tool_calls,
                allowed_tools: Some(vec!["test_tool".to_owned()]),
            },
        ));
        // Attempt a call to a catalog entry disallowed by the current settings.
        let name = if supports_tool_calls {
            "echo"
        } else {
            "test_tool"
        };
        let hidden = call("hidden", name);
        let (model, mut prompts) = ObservedModel::new(
            [
                ModelResponse::ToolCall(hidden.clone()),
                ModelResponse::FinalText("done".to_owned()),
            ],
            None,
        );
        let session = new_session();
        let running = start_with_tools(&session, model, tools);
        assert!(matches!(
            finish(&session, running).await,
            RoundOutcome::Completed(reply) if reply == "done"
        ));

        let first = prompts.try_recv().unwrap();
        let names: Vec<_> = first.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, visible);
        assert_eq!(
            prompts.try_recv().unwrap().history.as_slice(),
            [
                HistoryItem::User("question".to_owned()),
                HistoryItem::ToolCall(hidden),
                HistoryItem::ToolResult {
                    call_id: "hidden".to_owned(),
                    text: format!("unknown tool: {name}"),
                    is_error: true,
                },
            ],
        );
    }
}

#[tokio::test]
async fn actor_queues_and_cancels_while_a_tool_is_pending() {
    async fn submit(tx: &mpsc::Sender<Submission>, op: ClientOp) -> Option<RoundId> {
        let (reply, receipt) = oneshot::channel();
        assert!(tx.send(Submission::Client { op, reply }).await.is_ok());
        receipt.await.unwrap()
    }

    let (events, mut rx_event) = mpsc::channel(16);
    let session = Arc::new(Session::new(SessionState::default(), events));
    let (tx, rx) = mpsc::channel(4);
    let model = ScriptedModel::with_responses([
        ModelResponse::ToolCall(call("pending", "test_tool")),
        ModelResponse::FinalText("second reply".to_owned()),
    ]);
    let started = Arc::new(Notify::new());
    let mut catalog = ToolCatalog::default();
    catalog
        .register(TestTool {
            pause: Some(Arc::clone(&started)),
        })
        .unwrap();
    let tools = all_tools(catalog);
    let worker = tokio::spawn(handler::submission_loop(
        Arc::clone(&session),
        rx,
        Arc::new(model),
        tools,
    ));
    let first = submit(
        &tx,
        ClientOp::RoundInput {
            prompt: "first".to_owned(),
        },
    )
    .await
    .unwrap();
    started.notified().await;
    let second = submit(
        &tx,
        ClientOp::RoundInput {
            prompt: "second".to_owned(),
        },
    )
    .await
    .unwrap();
    assert!(
        submit(
            &tx,
            ClientOp::Op(Op::Cancel {
                round_id: first.clone()
            })
        )
        .await
        .is_none()
    );
    drop(tx);
    worker.await.unwrap();

    let mut terminals = Vec::new();
    while let Ok(event) = rx_event.try_recv() {
        if let Event::Finished { id, outcome } = event {
            terminals.push((id, outcome));
        }
    }
    assert!(matches!(
        terminals.as_slice(),
        [(first_id, RoundOutcome::Cancelled), (second_id, RoundOutcome::Completed(reply))]
            if first_id == &first && second_id == &second && reply == "second reply"
    ));
    assert_eq!(
        session.history_snapshot().as_slice(),
        [
            HistoryItem::User("first".to_owned()),
            HistoryItem::User("second".to_owned()),
            HistoryItem::Assistant("second reply".to_owned()),
        ],
    );
}
