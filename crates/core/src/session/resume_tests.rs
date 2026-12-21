use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::{Notify, mpsc};

use crate::{
    ConversationTurn, Event, HarnessError, Op, Result, RoundId, RoundOutcome, SessionHandle,
    SessionId, SessionSettings, SessionStore,
    model::{
        DeepSeekModel, HistoryItem, Model, ModelResponse, Prompt, RoundInterruption, ScriptedModel,
        ToolCall, ToolDefinition,
    },
    tools::{EchoTool, Tool, ToolFuture, ToolRegistry, ToolSetup},
};

#[path = "recovery_tests.rs"]
mod recovery_tests;

const CRASH_DIRECTORY: &str = "MINI_HARNESS_B5_CRASH_TEST_DIR";
const SAVED_INSTRUCTIONS: &str = "Follow the saved session instructions.";

fn settings(workspace: &Path) -> SessionSettings {
    let mut settings = SessionSettings::new(workspace.to_path_buf());
    settings.instructions = Some(SAVED_INSTRUCTIONS.to_owned());
    settings.model.name = "saved-model".to_owned();
    settings.tools.allowed_tools = Some(vec!["echo".to_owned()]);
    settings
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: r#"{"text":"persisted result"}"#.to_owned(),
        assistant_text: None,
    }
}

async fn submit(handle: &SessionHandle, text: &str) -> RoundId {
    handle.submit_round(text.to_owned()).await.unwrap().unwrap()
}

async fn finished(handle: &mut SessionHandle, id: &RoundId) -> String {
    loop {
        if let Event::Finished {
            id: finished,
            outcome,
        } = handle.next_event().await.unwrap()
        {
            assert_eq!(&finished, id);
            let RoundOutcome::Completed(reply) = outcome else {
                panic!("round did not complete");
            };
            return reply;
        }
    }
}

struct CaptureModel {
    model: ScriptedModel,
    prompts: mpsc::UnboundedSender<Prompt>,
}

impl Model for CaptureModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        self.prompts.send(prompt.clone()).unwrap();
        self.model.generate(prompt).await
    }
}

#[tokio::test]
async fn clean_resume_replays_every_completed_dialogue_and_preserves_the_next_prompt() {
    let mut captured = Vec::new();

    for restart in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let saved = settings(dir.path());
        let (prompts, mut observed) = mpsc::unbounded_channel();
        let mut handle = SessionHandle::new(store.clone(), saved.clone(), |_| {
            Ok(Arc::new(CaptureModel {
                model: ScriptedModel::with_responses([
                    ModelResponse::ToolCalls(call("clean-echo", "echo").into()),
                    ModelResponse::FinalText("first answer".to_owned()),
                    ModelResponse::FinalText("second answer".to_owned()),
                    ModelResponse::FinalText("follow-up answer".to_owned()),
                ]),
                prompts: prompts.clone(),
            }))
        })
        .await
        .unwrap();
        let id = handle.session_id();
        let first = submit(&handle, "first question").await;
        let second = submit(&handle, "second question").await;
        let compact = handle.submit_op(Op::Compact).await.unwrap().unwrap();

        if restart {
            handle.submit_op(Op::Shutdown).await.unwrap();
            let mut completed = Vec::new();
            handle
                .join_with_events(|event| {
                    if let Event::Finished {
                        id,
                        outcome: RoundOutcome::Completed(_),
                    } = event
                    {
                        completed.push(id);
                    }
                })
                .await
                .unwrap();
            assert_eq!(completed, [first.clone(), second.clone(), compact.clone()]);

            handle = SessionHandle::get(store, id, |config| {
                assert_eq!(config, &saved);
                Ok(Arc::new(CaptureModel {
                    model: ScriptedModel::with_responses([ModelResponse::FinalText(
                        "follow-up answer".to_owned(),
                    )]),
                    prompts: prompts.clone(),
                }))
            })
            .await
            .unwrap();
            assert_eq!(handle.session_id(), id);
            assert_eq!(
                handle.take_resume_transcript(),
                [
                    ConversationTurn {
                        id: first,
                        prompt: "first question".to_owned(),
                        reply: "first answer".to_owned()
                    },
                    ConversationTurn {
                        id: second,
                        prompt: "second question".to_owned(),
                        reply: "second answer".to_owned()
                    },
                ]
            );
            assert!(handle.take_resume_transcript().is_empty());
        } else {
            finished(&mut handle, &first).await;
            finished(&mut handle, &second).await;
            finished(&mut handle, &compact).await;
        }
        // The first dialogue sampled twice and the second sampled once.
        for _ in 0..3 {
            observed.recv().await.unwrap();
        }
        let follow = submit(&handle, "continue from that result").await;
        assert_eq!(finished(&mut handle, &follow).await, "follow-up answer");
        let prompt = observed.try_recv().unwrap();
        assert_eq!(prompt.instructions.as_deref(), Some(SAVED_INSTRUCTIONS));
        assert_eq!(
            prompt.history.last(),
            Some(&HistoryItem::User("continue from that result".to_owned()))
        );
        let tools = prompt
            .tools
            .iter()
            .map(|tool| {
                (
                    tool.name.clone(),
                    tool.description.clone(),
                    tool.parameters.clone(),
                )
            })
            .collect::<Vec<_>>();
        captured.push((prompt.step, prompt.instructions, prompt.history, tools));
        handle.join_with_events(|_| {}).await.unwrap();
    }

    assert_eq!(captured[0], captured[1]);
}

struct PauseTool(Arc<Notify>);

impl Tool for PauseTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "pause".to_owned(),
            description: "Wait for the crash fixture.".to_owned(),
            parameters: crate::tools::JsonSchema::object([], &[]),
        }
    }

    fn execute<'a>(
        &'a self,
        _: &'a ToolCall,
        _context: &'a crate::tools::ToolExecutionContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            self.0.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test]
#[ignore = "subprocess fixture for resume_after_process_exit_keeps_only_committed_context"]
async fn crash_fixture() {
    let Some(directory) = std::env::var_os(CRASH_DIRECTORY) else {
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    let store = SessionStore::new(directory.join("sessions"));
    let entered = Arc::new(Notify::new());
    let mut saved = settings(&directory);
    saved.tools.allowed_tools = None;
    let mut handle = SessionHandle::new_with_tools(store, saved, |config| {
        let mut registry = ToolRegistry::default();
        registry.register(EchoTool).unwrap();
        registry.register(PauseTool(Arc::clone(&entered))).unwrap();
        let model = ScriptedModel::with_responses([
            ModelResponse::FinalText("first answer".to_owned()),
            ModelResponse::FinalText("second answer".to_owned()),
            ModelResponse::ToolCalls(crate::model::ToolBatch {
                assistant_text: None,
                calls: vec![call("kept", "echo"), call("unpaired", "pause")],
            }),
        ]);
        Ok((
            Arc::new(model),
            Arc::new(ToolSetup::new(registry, config.tools.clone())),
        ))
    })
    .await
    .unwrap();

    for prompt in ["first question", "second question"] {
        let id = submit(&handle, prompt).await;
        finished(&mut handle, &id).await;
    }
    submit(&handle, "interrupted question").await;
    entered.notified().await;
    submit(&handle, "never started").await;
    fs::write(directory.join("ready.tmp"), handle.session_id().to_string()).unwrap();
    fs::rename(directory.join("ready.tmp"), directory.join("ready")).unwrap();
    std::future::pending::<()>().await;
}

struct CrashChild(Child);

impl Drop for CrashChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn wait_until_checkpoint(child: &mut CrashChild, directory: &Path) -> SessionId {
    let deadline = Instant::now() + Duration::from_secs(10);
    let ready = directory.join("ready");
    loop {
        if let Ok(id) = fs::read_to_string(&ready) {
            return id.parse().unwrap();
        }
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "fixture exited before saving the checkpoint"
        );
        assert!(
            Instant::now() < deadline,
            "fixture did not save the checkpoint"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn resume_after_process_exit_keeps_only_committed_context() {
    let directory = tempfile::tempdir().unwrap();
    let mut child = CrashChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "session::resume_tests::crash_fixture",
            ])
            .env(CRASH_DIRECTORY, directory.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let id = wait_until_checkpoint(&mut child, directory.path());
    let store = SessionStore::new(directory.path().join("sessions"));
    assert!(matches!(
        SessionHandle::get(store.clone(), id, |_| Ok(Arc::new(ScriptedModel::default()))).await,
        Err(HarnessError::SessionInUse(existing)) if existing == id
    ));
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());

    let (prompts, mut observed) = mpsc::unbounded_channel();
    let mut resumed = SessionHandle::get(store.clone(), id, |config| {
        let mut expected = settings(directory.path());
        expected.tools.allowed_tools = None;
        assert_eq!(config, &expected);
        Ok(Arc::new(CaptureModel {
            model: ScriptedModel::with_responses([
                ModelResponse::ToolCalls(call("new", "echo").into()),
                ModelResponse::FinalText("continued".to_owned()),
                ModelResponse::FinalText("continued again".to_owned()),
            ]),
            prompts,
        }))
    })
    .await
    .unwrap();

    let transcript = resumed.take_resume_transcript();
    let displayed: Vec<_> = transcript
        .iter()
        .map(|turn| (turn.prompt.as_str(), turn.reply.as_str()))
        .collect();
    assert_eq!(
        displayed,
        [
            ("first question", "first answer"),
            ("second question", "second answer")
        ]
    );
    assert!(observed.try_recv().is_err());
    let compact = resumed.submit_op(Op::Compact).await.unwrap().unwrap();
    finished(&mut resumed, &compact).await;

    let new_round = submit(&resumed, "continue").await;
    assert_eq!(finished(&mut resumed, &new_round).await, "continued");
    let first_prompt = observed.try_recv().unwrap();
    assert_eq!(
        first_prompt.instructions.as_deref(),
        Some(SAVED_INSTRUCTIONS)
    );
    assert_eq!(
        first_prompt.history.as_slice(),
        [
            HistoryItem::User("first question".to_owned()),
            HistoryItem::Assistant("first answer".to_owned()),
            HistoryItem::User("second question".to_owned()),
            HistoryItem::Assistant("second answer".to_owned()),
            HistoryItem::User("interrupted question".to_owned()),
            HistoryItem::ToolCallBatch(call("kept", "echo").into()),
            HistoryItem::ToolResult {
                call_id: "kept".to_owned(),
                text: "persisted result".to_owned(),
                is_error: false
            },
            HistoryItem::RoundInterrupted(RoundInterruption::Incomplete),
            HistoryItem::User("continue".to_owned()),
        ]
    );
    let second_prompt = observed.try_recv().unwrap();
    assert_eq!(second_prompt.instructions, first_prompt.instructions);

    let later = submit(&resumed, "continue again").await;
    assert_eq!(finished(&mut resumed, &later).await, "continued again");
    let later_prompt = observed.try_recv().unwrap();
    assert_eq!(
        later_prompt.instructions.as_deref(),
        Some(SAVED_INSTRUCTIONS)
    );
    assert_eq!(
        later_prompt
            .history
            .iter()
            .filter(|item| matches!(
                item,
                HistoryItem::RoundInterrupted(RoundInterruption::Incomplete)
            ))
            .count(),
        1,
    );
    resumed.join_with_events(|_| {}).await.unwrap();

    let mut reopened = SessionHandle::get(store, id, |_| Ok(Arc::new(ScriptedModel::default())))
        .await
        .unwrap();
    let turns = reopened.take_resume_transcript();
    assert_eq!(turns[..2], transcript);
    assert_eq!(
        turns
            .iter()
            .map(|turn| turn.id.clone())
            .skip(2)
            .collect::<Vec<_>>(),
        [new_round, later]
    );
    reopened.join().await.unwrap();
}

#[tokio::test]
async fn session_opens_and_resumes_with_its_configured_builtins() {
    for enabled in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::new(directory.path().join("sessions"));
        let mut config = SessionSettings::new(directory.path().to_path_buf());
        config.tools.allowed_tools = Some(enabled.then(|| "echo".to_owned()).into_iter().collect());
        let (prompts, mut observed) = mpsc::unbounded_channel();
        let model = |_: &SessionSettings| {
            let mut invalid = call("invalid", "echo");
            invalid.arguments = r#"{"text":42}"#.to_owned();
            Ok(Arc::new(CaptureModel {
                model: ScriptedModel::with_responses([
                    ModelResponse::ToolCalls(crate::model::ToolBatch {
                        assistant_text: None,
                        calls: vec![
                            call("echo-call", "echo"),
                            invalid,
                            call("unknown", "missing"),
                        ],
                    }),
                    ModelResponse::FinalText("finished".to_owned()),
                ]),
                prompts: prompts.clone(),
            }))
        };
        let mut previous_id = None;
        for _ in 0..2 {
            let mut session = match previous_id {
                None => SessionHandle::new(store.clone(), config.clone(), model).await,
                Some(id) => {
                    SessionHandle::get(store.clone(), id, |saved| {
                        assert_eq!(saved.tools, config.tools);
                        model(saved)
                    })
                    .await
                }
            }
            .unwrap();
            previous_id = Some(session.session_id());
            let round_id = submit(&session, "exercise tool routing").await;
            assert_eq!(finished(&mut session, &round_id).await, "finished");
            let first_prompt = observed.try_recv().unwrap();
            let tools: Vec<_> = first_prompt
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            let expected_tools: Vec<_> = enabled.then_some("echo").into_iter().collect();
            assert_eq!(tools, expected_tools);

            let follow_up = observed.try_recv().unwrap();
            let results: Vec<_> = follow_up
                .history
                .iter()
                .rev()
                .take(3)
                .map(|item| match item {
                    HistoryItem::ToolResult {
                        call_id,
                        text,
                        is_error,
                    } => (call_id.as_str(), text.as_str(), *is_error),
                    _ => panic!("expected a paired tool result"),
                })
                .collect();
            let (echo_text, echo_error) = if enabled {
                ("persisted result", false)
            } else {
                ("unknown tool: echo", true)
            };
            let invalid_text = if enabled {
                "echo expects a JSON object with a string text field"
            } else {
                "unknown tool: echo"
            };
            assert_eq!(
                results,
                [
                    ("unknown", "unknown tool: missing", true),
                    ("invalid", invalid_text, true),
                    ("echo-call", echo_text, echo_error),
                ]
            );
            session.join_with_events(|_| {}).await.unwrap();
        }
    }
}

#[tokio::test]
async fn incompatible_model_never_creates_a_session_or_keeps_the_resume_lock() {
    let directory = tempfile::tempdir().unwrap();
    let deepseek = |settings: &SessionSettings| {
        DeepSeekModel::with_settings(None, &settings.model).map(Arc::new)
    };
    for store in [
        SessionStore::new(directory.path().join("sessions")),
        SessionStore::in_memory(),
    ] {
        let mut config = settings(directory.path());
        config.model.name = "retired-model".into();
        assert!(matches!(
            SessionHandle::new(store.clone(), config.clone(), deepseek).await,
            Err(HarnessError::UnsupportedModel { .. })
        ));
        assert_eq!(store.latest(None).await.unwrap(), None);

        // An older adapter could persist a name the current adapter cannot resolve.
        let id = store.create(config.clone()).await.unwrap().writer.id();
        for _ in 0..2 {
            assert!(matches!(
                SessionHandle::get(store.clone(), id, deepseek).await,
                Err(HarnessError::UnsupportedModel { provider: "deepseek", name }) if name == config.model.name
            ));
        }
        assert_eq!(store.load(id).await.unwrap().settings, config);

        config.model.name = "deepseek-v4-pro".into();
        config.model.request_timeout = Duration::from_secs(17);
        let valid = SessionHandle::new(store.clone(), config.clone(), deepseek)
            .await
            .unwrap();
        let valid_id = valid.session_id();
        valid.join().await.unwrap();
        let resumed = SessionHandle::get(store, valid_id, |saved| {
            assert_eq!(saved.model, config.model);
            deepseek(saved)
        })
        .await
        .unwrap();
        resumed.join().await.unwrap();
    }
}

#[tokio::test]
async fn unrecognized_tool_settings_fail_on_open_and_resume() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().join("sessions"));
    let mut config = SessionSettings::new(directory.path().to_path_buf());
    config.tools.allowed_tools = Some(vec!["missing".to_owned()]);
    let model = |_: &SessionSettings| Ok(Arc::new(ScriptedModel::default()));

    assert!(matches!(
        SessionHandle::new(store.clone(), config.clone(), model).await,
        Err(HarnessError::UnknownConfiguredTool { name }) if name == "missing"
    ));
    assert_eq!(store.latest(None).await.unwrap(), None);

    // Simulate an older record with an unavailable tool.
    let stored = store.create(config).await.unwrap();
    let id = stored.writer.id();
    drop(stored);
    for _ in 0..2 {
        assert!(matches!(
            SessionHandle::get(store.clone(), id, model).await,
            Err(HarnessError::UnknownConfiguredTool { name }) if name == "missing"
        ));
    }
}
