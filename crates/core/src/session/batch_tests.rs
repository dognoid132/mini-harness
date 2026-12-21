use std::{path::PathBuf, sync::Arc, time::Duration};

use rusqlite::Connection;
use tokio::sync::{Notify, mpsc};

use crate::{
    Event, HarnessError, Op, Result, RoundId, RoundOutcome, SessionFailure, SessionHandle,
    SessionSettings, SessionStore, ToolCallOutcome,
    model::{
        HistoryItem, Model, ModelResponse, Prompt, ScriptedModel, ToolBatch, ToolCall,
        ToolDefinition,
    },
    tools::{Tool, ToolExecutionContext, ToolFuture, ToolOutput, ToolRegistry, ToolSetup},
};

fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
        assistant_text: None,
    }
}

fn batch(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse::ToolCalls(ToolBatch {
        assistant_text: Some("Checking the workspace.".to_owned()),
        calls,
    })
}

fn text(value: &str) -> ModelResponse {
    ModelResponse::FinalText(value.to_owned())
}

struct ObservedModel {
    script: ScriptedModel,
    prompts: mpsc::UnboundedSender<Prompt>,
}

impl Model for ObservedModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        self.prompts.send(prompt.clone()).unwrap();
        self.script.generate(prompt).await
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Timeout,
    Cancel,
    Panic,
    WriteFailure,
    CleanupFailure,
}

struct Gate {
    mode: Mode,
    entered: Notify,
    release: Notify,
    cleaning: Notify,
    clean_release: Notify,
}

impl Gate {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            entered: Notify::new(),
            release: Notify::new(),
            cleaning: Notify::new(),
            clean_release: Notify::new(),
        })
    }
}

struct Probe {
    path: PathBuf,
    fired: mpsc::UnboundedSender<String>,
    gate: Arc<Gate>,
    expected_calls: usize,
}

impl Tool for Probe {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "probe".to_owned(),
            description: "Observe batch execution.".to_owned(),
            parameters: crate::tools::JsonSchema::object([], &[]),
        }
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        context: &'a ToolExecutionContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            self.fired.send(call.id.clone()).unwrap();
            if call.id == "a" {
                let conn = Connection::open(&self.path).unwrap();
                let count: usize = conn
                    .query_row("SELECT count(*) FROM tool_invocations", [], |row| {
                        row.get::<_, i64>(0).map(|count| count as usize)
                    })
                    .unwrap();
                assert_eq!(count, self.expected_calls);
            }
            if call.id == "b" {
                let gate = Arc::clone(&self.gate);
                context
                    .register_cleanup(async move {
                        gate.cleaning.notify_one();
                        gate.clean_release.notified().await;
                        if matches!(gate.mode, Mode::CleanupFailure) {
                            return Err(HarnessError::ToolCleanup(
                                "test cleanup failed".to_owned(),
                            ));
                        }
                        Ok(())
                    })
                    .unwrap();
                self.gate.entered.notify_one();
                match self.gate.mode {
                    Mode::Timeout | Mode::Cancel => std::future::pending::<()>().await,
                    Mode::Panic => {
                        self.gate.release.notified().await;
                        panic!("test tool panic");
                    }
                    Mode::WriteFailure | Mode::CleanupFailure => self.gate.release.notified().await,
                }
            }
            ToolOutput {
                text: format!("result {}", call.id),
                is_error: false,
            }
        })
    }
}

async fn wait_for(notify: &Notify) {
    tokio::time::timeout(Duration::from_secs(2), notify.notified())
        .await
        .expect("test tool did not reach its synchronization point");
}

async fn submit(handle: &SessionHandle, question: &str) -> RoundId {
    handle
        .submit_round(question.to_owned())
        .await
        .unwrap()
        .unwrap()
}

fn results(database: &Connection) -> Vec<(String, String)> {
    let mut query = database
        .prepare("SELECT call_id, status FROM tool_invocations ORDER BY ordinal")
        .unwrap();
    query
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn round_status(database: &Connection, id: &RoundId) -> String {
    database
        .query_row(
            "SELECT status FROM rounds WHERE id = ?",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

fn model(
    responses: impl IntoIterator<Item = ModelResponse>,
) -> (Arc<ObservedModel>, mpsc::UnboundedReceiver<Prompt>) {
    let (prompts, observed) = mpsc::unbounded_channel();
    (
        Arc::new(ObservedModel {
            script: ScriptedModel::with_responses(responses),
            prompts,
        }),
        observed,
    )
}

fn setup_with_tool(
    tool: impl Tool + 'static,
    settings: &SessionSettings,
) -> Result<Arc<ToolSetup>> {
    let mut setup_with_tool = ToolRegistry::default();
    setup_with_tool.register(tool)?;
    Ok(Arc::new(ToolSetup::new(
        setup_with_tool,
        settings.tools.clone(),
    )))
}

#[tokio::test]
async fn all_calls_are_durable_before_dispatch_and_timeout_allows_the_batch_to_continue() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sqlite3");
    let store = SessionStore::new(dir.path().to_path_buf());
    let mut settings = SessionSettings::new(dir.path().to_path_buf());
    settings.execution.tool_timeout = Duration::from_millis(25);
    let (model, mut prompts) = model([
        batch(vec![
            call("a", "probe", "{}"),
            call("invalid", "probe", "{"),
            call("b", "probe", "{}"),
            call("c", "probe", "{}"),
        ]),
        text("done"),
    ]);
    let (fired, mut invocations) = mpsc::unbounded_channel();
    let gate = Gate::new(Mode::Timeout);
    let mut handle = SessionHandle::new_with_tools(store, settings, |settings| {
        let setup = setup_with_tool(
            Probe {
                path: path.clone(),
                fired,
                gate: Arc::clone(&gate),
                expected_calls: 4,
            },
            settings,
        )?;
        Ok((model, setup))
    })
    .await
    .unwrap();
    let id = submit(&handle, "run the batch").await;
    wait_for(&gate.cleaning).await;
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        results(&conn),
        [
            ("a".to_owned(), "succeeded".to_owned()),
            ("invalid".to_owned(), "rejected".to_owned()),
            ("b".to_owned(), "running".to_owned()),
            ("c".to_owned(), "pending".to_owned()),
        ]
    );
    assert_eq!(prompts.try_recv().unwrap().step, 1);
    assert!(prompts.try_recv().is_err());
    gate.clean_release.notify_one();
    let mut terminals = Vec::new();
    loop {
        match handle.next_event().await.unwrap() {
            Event::ToolFinished {
                call_id, outcome, ..
            } => terminals.push((call_id, outcome)),
            Event::Finished {
                id: finished,
                outcome,
            } => {
                assert_eq!(finished, id);
                assert!(matches!(outcome, RoundOutcome::Completed(ref reply) if reply == "done"));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        terminals,
        [
            ("a".to_owned(), ToolCallOutcome::Succeeded),
            ("invalid".to_owned(), ToolCallOutcome::Rejected),
            ("b".to_owned(), ToolCallOutcome::TimedOut),
            ("c".to_owned(), ToolCallOutcome::Succeeded),
        ]
    );
    assert_eq!(invocations.try_recv().unwrap(), "a");
    assert_eq!(invocations.try_recv().unwrap(), "b");
    assert_eq!(invocations.try_recv().unwrap(), "c");
    assert!(invocations.try_recv().is_err());
    let follow = prompts.try_recv().unwrap();
    let [
        HistoryItem::User(_),
        HistoryItem::ToolCallBatch(batch),
        outputs @ ..,
    ] = follow.history.as_slice()
    else {
        panic!("expected a complete batch")
    };
    assert_eq!(
        batch
            .calls
            .iter()
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "invalid", "b", "c"]
    );
    for (item, (id, is_error)) in
        outputs
            .iter()
            .zip([("a", false), ("invalid", true), ("b", true), ("c", false)])
    {
        assert!(
            matches!(item, HistoryItem::ToolResult { call_id, is_error: failed, .. } if call_id == id && *failed == is_error)
        );
    }
    assert_eq!(outputs.len(), 4);
    assert_eq!(results(&conn)[2].1, "timed_out");
    handle.join_with_events(|_| {}).await.unwrap();
}

#[tokio::test]
async fn cancellation_panic_and_failed_result_write_wait_for_cleanup_and_fence_the_queue() {
    for mode in [
        Mode::Cancel,
        Mode::Panic,
        Mode::WriteFailure,
        Mode::CleanupFailure,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let store = SessionStore::new(dir.path().to_path_buf());
        let settings = SessionSettings::new(dir.path().to_path_buf());
        let (model, mut prompts) = model([
            batch(vec![
                call("a", "probe", "{}"),
                call("b", "probe", "{}"),
                call("c", "probe", "{}"),
            ]),
            text("queued reply"),
        ]);
        let (fired, mut invocations) = mpsc::unbounded_channel();
        let gate = Gate::new(mode);
        let handle = SessionHandle::new_with_tools(store, settings, |settings| {
            let setup = setup_with_tool(
                Probe {
                    path: path.clone(),
                    fired,
                    gate: Arc::clone(&gate),
                    expected_calls: 3,
                },
                settings,
            )?;
            Ok((model, setup))
        })
        .await
        .unwrap();
        let first = submit(&handle, "first").await;
        wait_for(&gate.entered).await;
        let second = submit(&handle, "queued question").await;
        let conn = Connection::open(&path).unwrap();

        if matches!(mode, Mode::WriteFailure) {
            conn.execute_batch(
                "CREATE TRIGGER fail_result BEFORE UPDATE ON tool_invocations
                 WHEN NEW.call_id = 'b' AND NEW.result_sequence IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'failed to write b result'); END;",
            )
            .unwrap();
        }
        if matches!(mode, Mode::Cancel) {
            handle
                .submit_op(Op::Cancel {
                    round_id: first.clone(),
                })
                .await
                .unwrap();
        } else {
            gate.release.notify_one();
        }
        wait_for(&gate.cleaning).await;
        assert_eq!(round_status(&conn, &first), "running");
        assert_eq!(round_status(&conn, &second), "queued");
        assert_eq!(prompts.try_recv().unwrap().step, 1);
        assert!(prompts.try_recv().is_err());

        gate.clean_release.notify_one();
        let mut finalized = false;
        let mut started_next = false;
        let mut failure = None;
        handle.join_with_events(|event| match event {
            Event::Finished { id, outcome } if id == first => {
                assert!(!finalized);
                match mode {
                    Mode::Cancel => {
                        assert!(matches!(outcome, RoundOutcome::Cancelled));
                        assert_eq!(round_status(&conn, &first), "cancelled");
                    }
                    Mode::Panic => {
                        assert!(matches!(outcome, RoundOutcome::Failed(HarnessError::WorkerJoin(error)) if error.is_panic()));
                        assert_eq!(round_status(&conn, &first), "failed");
                    }
                    Mode::WriteFailure => assert!(matches!(outcome, RoundOutcome::Failed(HarnessError::SessionStorage(_)))),
                    Mode::CleanupFailure => assert!(matches!(outcome, RoundOutcome::Failed(HarnessError::ToolCleanup(_)))),
                    Mode::Timeout => unreachable!(),
                }
                finalized = true;
            }
            Event::Started(id) if id == second => {
                assert!(finalized);
                started_next = true;
            }
            Event::SessionStopped { reason } => {
                assert!(finalized);
                assert!(failure.replace(reason).is_none());
            }
            _ => {}
        }).await.unwrap();
        assert!(finalized);
        assert_eq!(invocations.try_recv().unwrap(), "a");
        assert_eq!(invocations.try_recv().unwrap(), "b");
        assert!(invocations.try_recv().is_err());
        let expected = match mode {
            Mode::Cancel => ["succeeded", "cancelled", "not_started"],
            Mode::Panic | Mode::CleanupFailure => ["succeeded", "failed", "not_started"],
            Mode::WriteFailure => ["succeeded", "running", "pending"],
            Mode::Timeout => unreachable!(),
        };
        assert_eq!(
            results(&conn)
                .iter()
                .map(|(_, status)| status.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        let expected_failure = match mode {
            Mode::WriteFailure => Some(SessionFailure::Storage),
            Mode::CleanupFailure => Some(SessionFailure::Cleanup),
            _ => None,
        };
        assert_eq!(failure, expected_failure);
        assert_eq!(started_next, failure.is_none());
        if failure.is_some() {
            assert_eq!(round_status(&conn, &second), "queued");
            assert!(prompts.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn invalid_batches_are_rejected_before_any_invocation_is_registered() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sqlite3");
    let mut settings = SessionSettings::new(dir.path().to_path_buf());
    settings.execution.max_calls_per_step = 2;
    let (model, _prompts) = model([
        batch(vec![
            call("duplicate", "echo", "{}"),
            call("duplicate", "echo", "{}"),
        ]),
        batch(vec![
            call("a", "echo", "{}"),
            call("b", "echo", "{}"),
            call("c", "echo", "{}"),
        ]),
    ]);
    let handle = SessionHandle::new(
        SessionStore::new(dir.path().to_path_buf()),
        settings,
        |_| Ok(model),
    )
    .await
    .unwrap();
    let first = submit(&handle, "duplicate").await;
    let second = submit(&handle, "oversized batch").await;
    let mut finished = 0;
    handle
        .join_with_events(|event| match event {
            Event::Started(_) | Event::Queued(_) => {}
            Event::Finished { id, outcome } => {
                if id == first {
                    assert!(matches!(
                        outcome,
                        RoundOutcome::Failed(HarnessError::InvalidModelResponse(_))
                    ));
                } else {
                    assert_eq!(id, second);
                    assert!(matches!(
                        outcome,
                        RoundOutcome::Failed(HarnessError::TooManyToolCalls { count: 3, limit: 2 })
                    ));
                }
                finished += 1;
            }
            _ => panic!("invalid batch must not produce tool events"),
        })
        .await
        .unwrap();
    assert_eq!(finished, 2);
    assert!(results(&Connection::open(path).unwrap()).is_empty());
}
