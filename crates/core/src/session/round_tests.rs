use super::{
    Session, Submission, handler,
    store::RoundRequest,
    tests::{start_record, test_session},
};
use crate::{
    HarnessError, Result,
    context_manager::{HistoryItem, ToolCall},
    model::{Model, ModelResponse, Prompt, RoundInterruption, ScriptedModel, ToolDefinition},
    protocol::{ClientOp, Event, Op},
    round::{RoundId, RoundOutcome},
    task::{RegularTask, TaskFinished},
    tools::{EchoTool, Tool, ToolFuture, ToolOutput, ToolRegistry, ToolSettings, ToolSetup},
};
use std::sync::Arc;
use tokio::sync::{Notify, mpsc, oneshot};

struct ObservedModel {
    script: ScriptedModel,
    prompts: mpsc::Sender<Prompt>,
    pause_at: Option<usize>,
    supports_tools: bool,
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
            supports_tools: true,
            release: Notify::new(),
        });
        (model, rx)
    }
}

impl Model for ObservedModel {
    fn supports_tool_calls(&self) -> bool {
        self.supports_tools
    }

    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        let request = prompt.clone();
        assert!(self.prompts.try_send(request).is_ok());
        if self.pause_at == Some(prompt.step) {
            self.release.notified().await;
        }
        self.script.generate(prompt).await
    }
}

#[tokio::test]
async fn model_timeout_fails_only_the_active_round_and_releases_the_queue() {
    use crate::{SessionHandle, SessionSettings, SessionStore};

    #[derive(Default)]
    struct TimeoutModel {
        started: Notify,
        release: Notify,
    }
    impl Model for TimeoutModel {
        async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
            if matches!(prompt.history.last(), Some(HistoryItem::User(text)) if text == "first") {
                self.started.notify_one();
                self.release.notified().await;
                return Err(HarnessError::ModelTimeout);
            }
            Ok(ModelResponse::FinalText("recovered".to_owned()))
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let model = Arc::new(TimeoutModel::default());
    let handle = SessionHandle::new(
        SessionStore::new(temp.path().to_owned()),
        SessionSettings::new(temp.path().to_owned()),
        |_| Ok(Arc::clone(&model)),
    )
    .await
    .unwrap();
    let first = handle
        .submit_round("first".to_owned())
        .await
        .unwrap()
        .unwrap();
    model.started.notified().await;
    let second = handle
        .submit_round("second".to_owned())
        .await
        .unwrap()
        .unwrap();
    model.release.notify_one();
    let mut finished = Vec::new();
    handle
        .join_with_events(|event| match event {
            Event::Finished { id, outcome } => {
                if id == first {
                    assert!(matches!(
                        outcome,
                        RoundOutcome::Failed(HarnessError::ModelTimeout)
                    ));
                } else {
                    assert!(
                        matches!(outcome, RoundOutcome::Completed(text) if text == "recovered")
                    );
                }
                finished.push(id);
            }
            Event::Started(id) if id == second => {
                assert_eq!(finished, std::slice::from_ref(&first))
            }
            Event::SessionStopped { .. } => panic!("model timeout stopped the session"),
            _ => {}
        })
        .await
        .unwrap();
    assert_eq!(finished, [first, second]);
}

#[tokio::test]
async fn tool_mode_change_is_rejected_while_running_or_queued() {
    use crate::{SessionHandle, SessionSettings, SessionStore, tools::ToolMode};

    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let mut settings = SessionSettings::new(temp.path().to_owned());
    settings.tools.allowed_tools = Some(Vec::new());
    let (model, mut prompts) = ObservedModel::new(
        ["one", "two"].map(|text| ModelResponse::FinalText(text.to_owned())),
        Some(1),
    );
    let mut handle =
        SessionHandle::new(store.clone(), settings.clone(), |_| Ok(Arc::clone(&model)))
            .await
            .unwrap();
    let id = handle.session_id();
    let change = || Op::SetToolMode {
        mode: ToolMode::OnDemand,
    };
    handle.submit_round("one".to_owned()).await.unwrap();
    assert!(prompts.recv().await.unwrap().tools.is_empty());
    assert!(matches!(
        handle.submit_op(change()).await,
        Err(HarnessError::SessionBusy)
    ));
    handle.submit_round("two".to_owned()).await.unwrap();
    assert!(matches!(
        handle.submit_op(change()).await,
        Err(HarnessError::SessionBusy)
    ));
    model.release.notify_one();
    assert!(prompts.recv().await.unwrap().tools.is_empty());
    model.release.notify_one();
    let mut finished = 0;
    while finished < 2 {
        if let Event::Finished { outcome, .. } = handle.next_event().await.unwrap() {
            assert!(matches!(outcome, RoundOutcome::Completed(_)));
            finished += 1;
        }
    }
    handle.join().await.unwrap();
    let resumed = SessionHandle::get(store, id, |saved| {
        assert_eq!(saved, &settings);
        Ok(Arc::new(ScriptedModel::default()))
    })
    .await
    .unwrap();
    resumed.submit_op(change()).await.unwrap();
    resumed.join().await.unwrap();
}

fn new_session() -> Arc<Session> {
    let (events, _rx) = mpsc::channel(1);
    test_session(events)
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: r#"{"text":"payload"}"#.to_owned(),
        assistant_text: None,
    }
}

fn echo_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::default();
    registry.register(EchoTool).unwrap();
    registry
}

fn all_tools(registry: ToolRegistry) -> Arc<ToolSetup> {
    Arc::new(ToolSetup::new(
        registry,
        ToolSettings {
            supports_tool_calls: true,
            mode: Default::default(),
            allowed_tools: None,
        },
    ))
}

async fn start(
    session: &Arc<Session>,
    model: Arc<ObservedModel>,
) -> (RoundId, oneshot::Receiver<RoundOutcome>) {
    start_with_tools(session, model, all_tools(echo_registry())).await
}

async fn start_with_tools(
    session: &Arc<Session>,
    model: Arc<ObservedModel>,
    tools: Arc<ToolSetup>,
) -> (RoundId, oneshot::Receiver<RoundOutcome>) {
    let id = RoundId::new();
    start_record(session, &id, RoundRequest::Input("question".to_owned())).await;
    let finished = session.spawn_task(id.clone(), RegularTask { model, tools });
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
    let outcome = finish(&session, start(&session, model).await).await;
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
                ModelResponse::ToolCalls(tool_call.clone().into()),
                ModelResponse::FinalText("done".to_owned()),
            ],
            None,
        );
        let outcome = finish(&session, start(&session, model).await).await;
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
                HistoryItem::ToolCallBatch(tool_call.into()),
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
            .map(|step| ModelResponse::ToolCalls(call(&format!("call-{step}"), "echo").into()))
            .collect();
        responses.push(if final_text {
            ModelResponse::FinalText("last step".to_owned())
        } else {
            ModelResponse::ToolCalls(call("call-8", "echo").into())
        });
        responses.push(ModelResponse::FinalText("one too many".to_owned()));
        let (model, mut prompts) = ObservedModel::new(responses, None);
        let outcome = finish(&session, start(&session, model).await).await;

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
            ModelResponse::ToolCalls(call("completed", "echo").into()),
            ModelResponse::FinalText("must not be committed".to_owned()),
        ],
        Some(2),
    );
    let running = start(&session, model).await;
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
            HistoryItem::ToolCallBatch(call("completed", "echo").into()),
            HistoryItem::ToolResult {
                call_id: "completed".to_owned(),
                text: "payload".to_owned(),
                is_error: false
            },
            HistoryItem::RoundInterrupted(RoundInterruption::Cancelled),
        ],
    );
}

#[tokio::test]
async fn queued_round_samples_history_after_predecessor_finishes() {
    let (events, _rx_event) = mpsc::channel(16);
    let session = test_session(events);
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
        all_tools(echo_registry()),
    ));

    for input in ["first", "second"] {
        let (reply, receipt) = oneshot::channel();
        let op = ClientOp::RoundInput {
            prompt: input.to_owned(),
        };
        assert!(tx.send(Submission::Client { op, reply }).await.is_ok());
        assert!(receipt.await.unwrap().unwrap().is_some());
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
            parameters: crate::tools::JsonSchema::object([], &[]),
        }
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        _context: &'a crate::tools::ToolExecutionContext,
    ) -> ToolFuture<'a> {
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
    let mut registry = echo_registry();
    registry.register(TestTool::default()).unwrap();
    let session = new_session();
    let (model, mut prompts) = ObservedModel::new(
        [
            ModelResponse::ToolCalls(call("echo-1", "echo").into()),
            ModelResponse::ToolCalls(call("test-1", "test_tool").into()),
            ModelResponse::FinalText("done".to_owned()),
        ],
        None,
    );
    let running = start_with_tools(&session, model, all_tools(registry)).await;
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
    for (configured, model_supports_tools, visible) in [
        (true, true, &["test_tool"][..]),
        (true, false, &[][..]),
        (false, true, &[][..]),
    ] {
        let mut registry = echo_registry();
        registry.register(TestTool::default()).unwrap();
        let tools = Arc::new(ToolSetup::new(
            registry,
            ToolSettings {
                supports_tool_calls: configured,
                mode: Default::default(),
                allowed_tools: Some(vec!["test_tool".to_owned()]),
            },
        ));
        let name = if configured && model_supports_tools {
            "echo"
        } else {
            "test_tool"
        };
        let hidden = call("hidden", name);
        let (mut model, mut prompts) = ObservedModel::new(
            [
                ModelResponse::ToolCalls(hidden.clone().into()),
                ModelResponse::FinalText("done".to_owned()),
            ],
            None,
        );
        Arc::get_mut(&mut model).unwrap().supports_tools = model_supports_tools;
        let session = new_session();
        let running = start_with_tools(&session, model, tools).await;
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
                HistoryItem::ToolCallBatch(hidden.into()),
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
        receipt.await.unwrap().unwrap()
    }

    let (events, mut rx_event) = mpsc::channel(16);
    let session = test_session(events);
    let (tx, rx) = mpsc::channel(4);
    let (model, mut prompts) = ObservedModel::new(
        [
            ModelResponse::ToolCalls(call("pending", "test_tool").into()),
            ModelResponse::FinalText("second reply".to_owned()),
        ],
        None,
    );
    let started = Arc::new(Notify::new());
    let mut registry = ToolRegistry::default();
    registry
        .register(TestTool {
            pause: Some(Arc::clone(&started)),
        })
        .unwrap();
    let tools = all_tools(registry);
    let worker = tokio::spawn(handler::submission_loop(
        Arc::clone(&session),
        rx,
        model,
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
    prompts.try_recv().unwrap();
    let next = prompts.try_recv().unwrap();
    assert!(next.history.ends_with(&[
        HistoryItem::RoundInterrupted(RoundInterruption::Cancelled),
        HistoryItem::User("second".to_owned()),
    ]));
    assert_eq!(
        session.history_snapshot().as_slice(),
        [
            HistoryItem::User("first".to_owned()),
            HistoryItem::ToolCallBatch(call("pending", "test_tool").into()),
            HistoryItem::ToolResult {
                call_id: "pending".to_owned(),
                text: "tool execution ended before a result was saved (cancelled)".to_owned(),
                is_error: true,
            },
            HistoryItem::RoundInterrupted(RoundInterruption::Cancelled),
            HistoryItem::User("second".to_owned()),
            HistoryItem::Assistant("second reply".to_owned()),
        ],
    );
}
